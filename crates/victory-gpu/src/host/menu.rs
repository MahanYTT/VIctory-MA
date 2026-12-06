//! The F1 settings menu, rendered with smooth anti-aliased Segoe UI / Consolas
//! text, 1px drop shadow, active-row highlight bar, and a refined Vice City palette.
//! Includes 100% of v2026.11.29.01 features: F2 advisor toggle, per-item descriptions,
//! CLEAR SHADER CACHE, GPU adapter picker, M&K key bindings, gamepad menu navigation,
//! GRAY SHADOW LIFT, FORCE 3X ON RTX 40, and Series S picture modes.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_DOWN, VK_ESCAPE, VK_F1, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_TAB, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use super::font::{Canvas, Rgb, blend_rgb, bpp, glyph, theme};
use super::{Host, HostList, transition};

mod share;

const ROWS: usize = 20;
const COLUMNS: u32 = 60;
const PRELOAD: usize = 0;
const CLEAR: usize = 1;
const RESET: usize = 2;
const EXPORT: usize = 3;
const IMPORT: usize = 4;
const LOGS: usize = 5;
const CLOSE: usize = 6;
const SAVE_QUIT: usize = 7;
const SAVE_RESTART: usize = 8;
const SAVE_NEXT: usize = 9;
const EXPORT_SETTINGS: usize = 10;
const IMPORT_SETTINGS: usize = 11;
const IMPORT_NAME: usize = 56;
const SCENE_DRAWS: u64 = 100;
const UPLOADS: usize = 4;

const ABOUT_PRELOAD: [&str; 3] = [
    "MAKES EVERY SHADER AHEAD, THEN STARTS THE GAME AGAIN.",
    "TAKES A WHILE: MAYBE A LONG TIME, DEPENDING ON HARDWARE.",
    "A LATER UPDATE OF THIS BUILD MAY NEED A NEW PRELOAD.",
];
const ABOUT_CLEAR: [&str; 3] = [
    "DELETES THE SHADERS AND PIPELINES MADE SO FAR AND RESTARTS.",
    "THE FIRST START AFTER IT MAY MISS PARTS OF THE PICTURE:",
    "START ONCE MORE, OR PRELOAD SHADERS. SAVES ARE KEPT.",
];
const CONFIRM_CLEAR: &str = "ENTER AGAIN: SAVE, CLOSE THE GAME AND CLEAR SHADERS";
const ABOUT_EXPORT: [&str; 3] = [
    "MAKES A ZIP OF YOUR SAVE IN SAVES, IN THE FOLDER OF",
    "GAME_SCARLETT_MASTER.EXE. SEND THAT ZIP TO SHARE IT.",
    "YOUR SAVE STAYS AS IT IS. GAME SETTINGS ARE LEFT OUT.",
];
const ABOUT_IMPORT: [&str; 3] = [
    "PUT A SAVE ZIP INTO SAVES, IN THE FOLDER OF",
    "GAME_SCARLETT_MASTER.EXE, THEN PRESS ENTER HERE AND",
    "PICK IT FROM THE LIST. YOUR GAME SETTINGS ARE KEPT.",
];
const ABOUT_LOGS: [&str; 3] = [
    "ZIPS THE NEWEST PLAY LOG AND CRASH LOGS AND SHOWS THE ZIP",
    "IN FILE EXPLORER: ATTACH THAT ZIP TO YOUR ISSUE REPORT.",
    "NO SAVES, SETTINGS OR GAME FILES GO IN IT.",
];
/// The note while the logs are zipped (on a thread of its own: a large log takes a moment).
const ZIPPING_LOGS: &str = "ZIPPING THE LOGS, ONE MOMENT";
/// The notes when the zip thread is done: the zip is made, no log was found, or it failed.
const ZIPPED_LOGS: &str = "FILE EXPLORER OPENS WITH THE ZIP";
const NO_LOGS_FOUND: &str = "NO LOG FOUND: NOTHING WAS ZIPPED";
/// What the zip thread says when it is done, taken by [`Menu::frame`] into the note.
static ZIP_DONE: Mutex<Option<String>> = Mutex::new(None);
/// Target NVIDIA driver shader heap size (`0x001ABC0F`) applied from the F1 menu.
const NV_HEAP_TARGET_MB: u32 = 2048;
/// Confirmation note when `NVIDIA SHADER HEAP` is already at 2048 MB.
const CONFIRM_NV_HEAP_REAPPLY: &str = "ALREADY 2048 MB. PRESS ENTER AGAIN TO RE-APPLY";
/// Prevents opening multiple overlapping UAC prompts for `nv-profile`.
static NV_HEAP_RUNNING: AtomicBool = AtomicBool::new(false);
/// Result posted by the `victory-nv-profile` background thread: `(optional new row label, note)`.
static NV_HEAP_DONE: Mutex<Option<(Option<String>, String)>> = Mutex::new(None);

/// The note for how zipping the logs went; `true`: the zip is made and should be shown.
fn zip_note(outcome: &std::io::Result<(PathBuf, Vec<String>)>) -> (String, bool) {
    use std::io::ErrorKind;
    match outcome {
        Ok((_, names)) if names.is_empty() => (NO_LOGS_FOUND.to_owned(), false),
        Ok(_) => (ZIPPED_LOGS.to_owned(), true),
        Err(e) if e.kind() == ErrorKind::NotFound && e.to_string() == "no logs found" => (NO_LOGS_FOUND.to_owned(), false),
        Err(e) => {
            let why = match e.kind() {
                ErrorKind::PermissionDenied => "ACCESS DENIED",
                ErrorKind::StorageFull | ErrorKind::QuotaExceeded => "DISK FULL",
                ErrorKind::NotFound => "A LOG OR FOLDER IS GONE",
                _ => "SEE THE LOG FILE",
            };
            (format!("ZIP FAILED: {why}"), false)
        }
    }
}
const PICK_TITLE: &str = "IMPORT SAVE";
const PICK_HELP: &str = "UP/DOWN PICK   ENTER TWICE IMPORTS IT";
const PICK_NONE: &str = "NONE YET: PUT A SAVE ZIP INTO SAVES IN THE GAME FOLDER";
const PICK_BACK: &str = "BACK TO THE SETTINGS";
const ABOUT_PICK: [&str; 3] = [
    "THE SAVE ZIPS IN SAVES, IN THE GAME FOLDER, NEWEST FIRST.",
    "ENTER TWICE: THE GAME RESTARTS WITH THE SAVE PICKED.",
    "YOUR OLD SAVE IS ZIPPED INTO SAVES FIRST, SO IT IS KEPT.",
];
const CONFIRM_IMPORT: &str = "ENTER AGAIN: IMPORT IT AND RESTART THE GAME";
const CONFIRM_PRELOAD: &str = "ENTER AGAIN: SAVE, CLOSE THE GAME AND PRELOAD";

const MFG: &str = "VICTORY_MFG_UNLOCKER";
const FORCE_MFG: &str = "VICTORY_FORCE_MFG_RTX40";
const PERF_PRESET: &str = "VICTORY_PERF_PRESET";
const ABOUT_FORCE_MFG: [&str; 3] = [
    "RTX 40: LEGACY 3X FRAME GEN FLAG (PREFER MFG UNLOCKER ABOVE",
    "FOR BUILT-IN IN-PROCESS 2X-6X MULTI-FRAME GEN ON RTX 40).",
    "IF THE CARD GIVES FEWER, 2X STAYS. APPLIES AT NEXT START.",
];
const ABOUT_MFG: [&str; 3] = [
    "RTX 40: BUILT-IN IN-PROCESS 2X-6X DLSS MULTI-FRAME GEN",
    "(PATCHES LOADED DLSS-G IN MEMORY, NO EXTERNAL DLLS NEEDED).",
    "TURN ON, SAVE AND RESTART, THEN PICK 3X-6X ABOVE.",
];
const DLSS: &str = "VICTORY_MENU_DLSS";
const FSR: &str = "VICTORY_MENU_FSR";
const DITTO_UPSCALE: &str = "VICTORY_DITTOSR_UPSCALE";
const FG_TYPE: &str = "VICTORY_MENU_FG_TYPE";
const DLSS_PRESET: &str = "VICTORY_DLSS_PRESET";
/// Sharpening after DLSS (`crate::sharpen`) and which filter, live.
const SHARPEN: &str = crate::sharpen::SWITCH;
const SHARPENER: &str = crate::sharpen::SHARPENER;
const ABOUT_NO_DLSS: [&str; 3] = [
    "NVIDIA DLSS FILES MISSING (ABOUT 70 MB FROM NVIDIA).",
    "IN VICTORY PLAY, SAVE AND RESTART NOW TO DOWNLOAD.",
    "FOR THE SCRIPT LAUNCHER, RUN GET-NVIDIA-DLSS.CMD.",
];
const FRAMEGEN: &str = "VICTORY_MENU_FRAMEGEN";
const ABOUT_FRAMEGEN_RESTART: [&str; 3] = [
    "RESTART REQUIRED TO ENABLE FRAME GENERATION: THIS RUN",
    "STARTED WITHOUT IT. SAVE AND RESTART NOW TURNS IT ON.",
    "AFTER THAT IT CHANGES, OR TURNS OFF, LIVE.",
];
const REFLEX: &str = "VICTORY_REFLEX";
const ABOUT_REFLEX_RESTART: [&str; 3] = [
    "RESTART REQUIRED TO START REFLEX: THIS RUN STARTED WITH",
    "IT OFF AND WITHOUT FRAME GEN. SAVE AND RESTART NOW",
    "TURNS IT ON. AFTER THAT IT CHANGES, OR TURNS OFF, LIVE.",
];
const CONSOLE: &str = "VICTORY_MENU_CONSOLE";
const X_RES: &str = "VICTORY_MENU_RES";
const S_RES: &str = "VICTORY_MENU_S_RES";
/// The Series S picture's size (the output; `S_RES` is the scene's).
const S_OUT: &str = "VICTORY_MENU_S_OUT";
/// Shown when 3840x2160 is picked: the one run of it (2026-12-02) peaked at
/// 5.6 GB of the card's memory, too near an 8 GB card's budget to trust.
const S_OUT_4K_NOTE: &str = "UNDER 10 GB OF VIDEO MEMORY 4K MAY STRUGGLE OR CRASH";
/// Which top corner the frame-rate line and the stats panel are in ([`hud_right`]).
const HUD_SIDE: &str = "VICTORY_HUD_SIDE";
const S_MODES: [(&str, &str); 4] = [("720", "quality"), ("626", "balanced"), ("540", "performance"), ("360", "ultraperformance")];
const ABOUT_S_RES: [&str; 3] = [
    "AT 1080P THE VALUES ARE SCENE SIZES. AT 1440P OR 4K",
    "THE ROW SHOWS YOUR MODE AND ITS TARGET SIZE IF DLSS RUNS.",
    "WITHOUT DLSS THE OUTPUT STAYS AT 1080P. NO DLAA HERE.",
];
const REPO: &str = "GITHUB.COM/MAHANYTT/VICTORY-MA";
const ADAPTER: &str = "VICTORY_ADAPTER";
/// Unified ray-tracing selector; saved as `VICTORY_HW_RT` / `VICTORY_BVH_BUILDER`.
const RT: &str = "VICTORY_MENU_RT";
/// Live native first-person camera toggle (`VICTORY_FIRST_PERSON`, also `F5`).
const FIRST_PERSON: &str = "VICTORY_FIRST_PERSON";
/// Opt-in NVIDIA NVAPI CPU-Visible VRAM (CVV) heap fallback (`VICTORY_CVV=1`).
const CVV: &str = "VICTORY_CVV";
/// Read-only / clickable NVIDIA driver shader-heap (`0x001ABC0F`) action row.
const NV_HEAP: &str = "VICTORY_MENU_NV_HEAP";
const BINDS: &str = "VICTORY_MENU_KEY_BINDINGS";
const BINDS_TITLE: &str = "KEY BINDINGS";
const BINDS_HELP: &str = "UP/DOWN PICK   ENTER: BIND KEY   DEL: UNBIND";
const BINDS_BACK: &str = "BACK TO THE SETTINGS";
const BINDS_OFF: &str = "TURN ON MOUSE AND KEYBOARD AND RESTART FIRST";
const ABOUT_BINDS: [&str; 3] = [
    "PRESS ANY KEY OR MOUSE BUTTON TO BIND, OR DELETE TO CLEAR.",
    "ESC CANCELS. LEFT/RIGHT CHANGES THE SENSITIVITY.",
    "SAVED TO BINDINGS.INI AND USED AT ONCE.",
];

fn shown_name(name: &str) -> String {
    name.chars()
        .map(|c| c.to_ascii_uppercase())
        .map(|c| if c.is_ascii() && glyph(c as u8) != glyph(b'#') { c } else { '-' })
        .take(IMPORT_NAME)
        .collect()
}

struct Item {
    var: &'static str,
    label: &'static str,
    values: &'static [(&'static str, &'static str)],
    live: bool,
}

impl Item {
    fn values(&self) -> &'static [(&'static str, &'static str)] {
        if self.var == ADAPTER { adapters() } else { self.values }
    }
}

fn adapters() -> &'static [(&'static str, &'static str)] {
    static ALL: OnceLock<&'static [(&'static str, &'static str)]> = OnceLock::new();
    ALL.get_or_init(|| {
        let mut all: Vec<(&'static str, &'static str)> = vec![("", "AUTO")];
        #[cfg(windows)]
        // SAFETY: plain DXGI factory and adapter enumeration queries.
        unsafe {
            use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1};
            if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
                for i in 0.. {
                    let Ok(adapter) = factory.EnumAdapters1(i) else { break };
                    let Ok(desc) = adapter.GetDesc1() else { continue };
                    if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 || (desc.DedicatedVideoMemory as u64) < (2 << 30) {
                        continue;
                    }
                    let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
                    let name = String::from_utf16_lossy(&desc.Description[..len]).trim().to_owned();
                    if all.iter().any(|(v, _)| *v == name) {
                        continue;
                    }
                    let gb = (desc.DedicatedVideoMemory as u64 + (512 << 20)) >> 30;
                    let shown = format!("{} {gb} GB", name.trim_start_matches("NVIDIA ").trim_start_matches("GeForce ").to_ascii_uppercase());
                    all.push((Box::leak(name.into_boxed_str()), Box::leak(shown.into_boxed_str())));
                }
            }
        }
        Box::leak(all.into_boxed_slice())
    })
}

fn label_of(item: &Item) -> &'static str {
    item.label
}

const ON_UNSET: &[(&str, &str)] = &[("1", "ON"), ("", "OFF")];
const UNSET_ON: &[(&str, &str)] = &[("", "OFF"), ("1", "ON")];
const DEFAULT_ON_OFF: &[(&str, &str)] = &[("", "ON (DEFAULT)"), ("0", "OFF")];
/// Screen effects: the game's own (ON) unless its `VICTORY_NO_*` switch is `1`.
const EFFECT: &[(&str, &str)] = &[("", "ON"), ("1", "OFF")];
const STAGES: &[(&str, &str)] = &[("2", "2"), ("1", "1"), ("0", "0 OFF")];
const GAME_BOOL_ON_OFF: &[(&str, &str)] = &[("", "GAME DEFAULT"), ("1", "ON"), ("0", "OFF")];
const GAME_BOOL_OFF_ON: &[(&str, &str)] = &[("", "GAME DEFAULT"), ("0", "OFF"), ("1", "ON")];
const GAME_QUALITY_4: &[(&str, &str)] = &[("", "GAME DEFAULT"), ("0", "LOW"), ("1", "MEDIUM"), ("2", "HIGH"), ("3", "ULTRA")];
const GAME_QUALITY_3: &[(&str, &str)] = &[("", "GAME DEFAULT"), ("0", "LOW"), ("1", "MEDIUM"), ("2", "HIGH")];
const GAME_OFF_LOW_HIGH: &[(&str, &str)] = &[("", "GAME DEFAULT"), ("0", "OFF"), ("1", "LOW"), ("2", "HIGH")];
const ABOUT_SHADOW_LIFT: [&str; 3] = [
    "BRIGHTENS DARK SCENE PIXELS BEFORE THE INTERFACE.",
    "0% IS OFF, 100% IS THE MAXIMUM GRAY LIFT.",
    "APPLIES LIVE AND SAVES WITHOUT RESTARTING.",
];
const ABOUT_EXPOSURE: [&str; 3] = [
    "BRIGHTENS OR DARKENS THE PICTURE, BEFORE THE INTERFACE.",
    "+1 IS TWICE THE LIGHT. THE GAME'S OWN EXPOSURE STAYS.",
    "APPLIES LIVE AND SAVES WITHOUT RESTARTING.",
];

#[rustfmt::skip]
const ITEMS: &[Item] = &[
    // --- DISPLAY & FRAME GENERATION ---
    Item { var: "VICTORY_ADVISOR", label: "WHAT LIMITS FPS (F2)", values: &[("0", "OFF"), ("1", "ON")], live: true },
    Item { var: "VICTORY_MENU_DLSS", label: "DLSS", values: &[("quality", "QUALITY"), ("balanced", "BALANCED"), ("performance", "PERFORMANCE"), ("ultraperformance", "ULTRA PERFORMANCE"), ("dlaa", "DLAA (NATIVE)"), ("off", "OFF")], live: false },
    Item { var: "VICTORY_MENU_FSR", label: "FSR", values: &[("quality", "QUALITY"), ("balanced", "BALANCED"), ("performance", "PERFORMANCE"), ("ultraperformance", "ULTRA PERFORMANCE"), ("native", "NATIVE AA"), ("off", "OFF")], live: false },
    Item { var: DITTO_UPSCALE, label: "DITTOSR UPSCALER (DLL)", values: UNSET_ON, live: false },
    Item { var: "VICTORY_MENU_FRAMEGEN", label: "FRAME GENERATION", values: &[("0", "OFF"), ("2", "2X"), ("3", "3X"), ("4", "4X"), ("5", "5X"), ("6", "6X (MOST)")], live: false },
    Item { var: "VICTORY_MENU_FG_TYPE", label: "FRAME GEN TYPE", values: &[("auto", "AUTO"), ("dlss", "DLSS"), ("fsr", "FSR 3"), ("fsr4", "FSR 4"), ("mvfg", "MVFG (ANY GPU)"), ("ditto", "DITTOSR (DLL)")], live: false },
    Item { var: "VICTORY_MOVIE_GATE", label: "FRAME GEN PAUSED IN MOVIES", values: UNSET_ON, live: false },
    Item { var: "VICTORY_FRAMEGEN_HUDLESS", label: "FRAME GEN HUDLESS UI", values: DEFAULT_ON_OFF, live: false },
    Item { var: "VICTORY_FG_PACE_MADE", label: "FRAME GEN CADENCE PACER", values: &[("", "AUTO"), ("1", "ON"), ("0", "OFF")], live: false },
    Item { var: "VICTORY_FG_LIMIT_FPS", label: "FRAME GEN FPS LIMIT", values: &[("", "AUTO"), ("0", "UNCAPPED"), ("60", "60"), ("90", "90"), ("120", "120"), ("144", "144"), ("165", "165"), ("240", "240")], live: false },
    Item { var: MFG, label: "MFG UNLOCKER (RTX 40 6X)", values: UNSET_ON, live: false },
    Item { var: FORCE_MFG, label: "FORCE 3X ON RTX 40 (LEGACY)", values: UNSET_ON, live: false },
    Item { var: "VICTORY_MENU_FPS", label: "FRAME RATE CAP", values: &[("1000", "NONE"), ("240", "240"), ("165", "165"), ("144", "144"), ("120", "120"), ("90", "90"), ("60", "60"), ("30", "30 (THE GAME)")], live: false },
    Item { var: "VICTORY_GAME_SYNC_INTERVAL", label: "GAME VSYNC INTERVAL", values: &[("", "GAME DEFAULT"), ("0", "OFF"), ("1", "FULL RATE"), ("2", "HALF RATE")], live: true },
    Item { var: REFLEX, label: "NVIDIA REFLEX", values: &[("", "OFF"), ("on", "ON"), ("boost", "ON + BOOST")], live: false },
    Item { var: "VICTORY_REFLEX_SLEEP", label: "REFLEX FRAME SLEEP", values: DEFAULT_ON_OFF, live: true },
    Item { var: "VICTORY_ANTILAG2", label: "AMD RADEON ANTI-LAG 2", values: UNSET_ON, live: true },
    Item { var: "VICTORY_FG_LESS_CPU", label: "FSR FG LOW-CPU PACING", values: DEFAULT_ON_OFF, live: false },
    Item { var: "VICTORY_FSR_VERSION", label: "FSR UPSCALER VERSION", values: &[("", "AUTO (NEWEST)"), ("3", "FSR 3.X"), ("3.1", "FSR 3.1.X"), ("4", "FSR 4.X")], live: false },
    Item { var: "VICTORY_EVEN_PACING", label: "EVEN FRAME PACING", values: UNSET_ON, live: true },
    Item { var: "VICTORY_FPS_LINE", label: "FPS AT THE TOP", values: &[("1", "ON"), ("0", "OFF")], live: true },
    Item { var: HUD_SIDE, label: "FPS AND STATS POSITION", values: &[("left", "TOP LEFT"), ("right", "TOP RIGHT")], live: true },
    Item { var: "VICTORY_PANEL", label: "STATS PANEL (F3)", values: &[("0", "OFF"), ("1", "ON")], live: true },
    Item { var: "VICTORY_UI_PCT", label: "MENU UI SCALE", values: &[("", "AUTO"), ("85", "85%"), ("100", "100%"), ("115", "115%"), ("130", "130%"), ("150", "150%"), ("175", "175%"), ("200", "200%")], live: true },
    Item { var: "VICTORY_MENU_OPACITY", label: "MENU BACKDROP TINT", values: &[("", "OBSIDIAN (DEFAULT)"), ("100", "SOLID OLED"), ("85", "SOFT PLUM"), ("75", "MIDNIGHT")], live: true },
    Item { var: "VICTORY_FULLSCREEN", label: "FULLSCREEN (NO BORDER)", values: &[("", "OFF (WINDOWED)"), ("1", "BORDERLESS FIT"), ("stretch", "BORDERLESS STRETCH")], live: false },
    Item { var: "VICTORY_FULLSCREEN_BARS", label: "ULTRAWIDE BLACK BARS", values: DEFAULT_ON_OFF, live: false },
    Item { var: "VICTORY_TEARING", label: "ALLOW TEARING (VRR / LOW LAG)", values: DEFAULT_ON_OFF, live: false },
    Item { var: "VICTORY_DARK_TITLE", label: "DARK WINDOW TITLE BAR", values: DEFAULT_ON_OFF, live: false },
    Item { var: "VICTORY_KEEP_AWAKE", label: "KEEP SCREEN AWAKE", values: DEFAULT_ON_OFF, live: false },
    Item { var: "VICTORY_HDR", label: "HDR10 OUTPUT (PQ / BT.2020)", values: UNSET_ON, live: false },
    Item { var: "VICTORY_HDR_MAX_NITS", label: "HDR PEAK BRIGHTNESS", values: &[("", "AUTO (DISPLAY)"), ("400", "400 NITS"), ("600", "600 NITS"), ("800", "800 NITS"), ("1000", "1000 NITS"), ("1400", "1400 NITS"), ("2000", "2000 NITS"), ("4000", "4000 NITS")], live: false },
    Item { var: "VICTORY_HDR_PAPER_WHITE", label: "HDR UI PAPER WHITE", values: &[("", "150 NITS (DEFAULT)"), ("80", "80 NITS"), ("100", "100 NITS"), ("120", "120 NITS"), ("200", "200 NITS"), ("250", "250 NITS"), ("300", "300 NITS"), ("400", "400 NITS")], live: true },
    Item { var: "VICTORY_HUD_PLACEMENT", label: "ULTRAWIDE HUD PLACEMENT", values: &[("", "CENTERED 16:9"), ("edges", "SCREEN EDGES")], live: true },
    Item { var: "VICTORY_HUD_SCALE", label: "GAME HUD SCALE", values: &[("", "100% (DEFAULT)"), ("0.75", "75%"), ("0.85", "85%"), ("1.15", "115%"), ("1.25", "125%")], live: true },
    Item { var: ADAPTER, label: "GPU", values: &[("", "AUTO")], live: false },
    Item { var: "VICTORY_MENU_CONSOLE", label: "CONSOLE", values: &[("series-x", "SERIES X"), ("series-s", "SERIES S (FASTER)")], live: false },
    Item { var: X_RES, label: "SERIES X PICTURE", values: &[("1440", "2560X1440"), ("3440", "3440X1440 (21:9)"), ("5120", "5120X1440 (32:9)"), ("wide", "AUTO ULTRAWIDE"), ("1080", "1920X1080"), ("936", "1664X936"), ("720", "1280X720"), ("1080to1440", "1080P TO 1440P"), ("4k", "3840X2160")], live: false },
    Item { var: S_RES, label: "SERIES S PICTURE", values: &[("720", "1280X720 (THE GAME)"), ("626", "1113X626"), ("540", "960X540"), ("360", "640X360 (FASTEST)")], live: false },
    Item { var: S_OUT, label: "PICTURE SIZE", values: &[("", "1920X1080 (THE GAME)"), ("1440", "2560X1440"), ("4k", "3840X2160")], live: false },
    Item { var: "VICTORY_DLSS_PRESET", label: "DLSS MODEL", values: &[("", "DEFAULT"), ("auto", "AUTO (BY MODE)"), ("k", "K"), ("j", "J"), ("m", "M"), ("l", "L")], live: false },
    Item { var: SHARPEN, label: "SHARPEN AMOUNT", values: &[("0", "OFF"), ("0.05", "0.05"), ("0.1", "0.1"), ("0.15", "0.15"), ("0.2", "0.2"), ("0.25", "0.25"), ("0.3", "0.3"), ("0.35", "0.35"), ("0.4", "0.4"), ("0.45", "0.45"), ("0.5", "0.5"), ("0.55", "0.55"), ("0.6", "0.6"), ("0.65", "0.65"), ("0.7", "0.7"), ("0.75", "0.75"), ("0.8", "0.8"), ("0.85", "0.85"), ("0.9", "0.9"), ("0.95", "0.95"), ("1", "1.0"), ("1.1", "1.1"), ("1.2", "1.2"), ("1.3", "1.3"), ("1.4", "1.4"), ("1.5", "1.5"), ("1.6", "1.6"), ("1.7", "1.7"), ("1.8", "1.8"), ("1.9", "1.9"), ("2", "2.0 (MAX)")], live: true },
    Item { var: SHARPENER, label: "SHARPENER", values: &[("", "NIS"), ("cas", "CAS")], live: true },

    // --- CONTROLS & CONTROLLERS ---
    Item { var: "VICTORY_CONTROLS", label: "CONTROLS", values: &[("", "AUTO"), ("keyboard", "KEYBOARD"), ("gamepad", "GAMEPAD"), ("dualsense", "DUALSENSE (NATIVE)")], live: false },
    Item { var: "VICTORY_PROMPTS", label: "BUTTON PROMPTS", values: &[("", "AUTO"), ("xbox", "XBOX"), ("ps", "PLAYSTATION"), ("kb", "KEYBOARD")], live: false },
    Item { var: "VICTORY_MOUSE_CAPTURE", label: "MOUSE CAPTURE (F9)", values: UNSET_ON, live: false },
    Item { var: "VICTORY_MNK", label: "MOUSE AND KEYBOARD", values: UNSET_ON, live: false },
    Item { var: "VICTORY_NATIVE_MOUSE", label: "NATIVE 1:1 MOUSE AIM", values: DEFAULT_ON_OFF, live: false },
    Item { var: BINDS, label: "KEY BINDINGS", values: &[("", "ENTER OPENS")], live: false },
    Item { var: "VICTORY_KEYBOARD_DRIVING", label: "KEYBOARD DRIVING HELPERS", values: DEFAULT_ON_OFF, live: true },
    Item { var: "VICTORY_VEHICLE_AUTO_CENTER", label: "VEHICLE AUTO-CENTER (F8)", values: &[("", "OFF"), ("auto", "AUTO (1.5S DELAY)"), ("1", "ON")], live: true },
    Item { var: "VICTORY_LMB_MELEE", label: "LEFT CLICK MELEE (UNARMED)", values: UNSET_ON, live: true },
    Item { var: FIRST_PERSON, label: "FIRST PERSON VIEW (F5)", values: UNSET_ON, live: true },
    Item { var: "VICTORY_MOUSE_SENS", label: "NATIVE MOUSE SENSITIVITY", values: &[("", "0.0015 (DEFAULT)"), ("0.0005", "0.0005"), ("0.0008", "0.0008"), ("0.001", "0.001"), ("0.002", "0.002"), ("0.003", "0.003"), ("0.0045", "0.0045"), ("0.006", "0.006")], live: true },
    Item { var: "VICTORY_ADS_SENS", label: "AIM (ADS) SENSITIVITY SCALE", values: &[("", "1.0X (DEFAULT)"), ("0.4", "0.4X"), ("0.5", "0.5X"), ("0.6", "0.6X"), ("0.7", "0.7X"), ("0.8", "0.8X"), ("0.9", "0.9X"), ("1.25", "1.25X"), ("1.5", "1.5X")], live: true },
    Item { var: "VICTORY_MOUSE_INVERT_Y", label: "INVERT MOUSE LOOK Y", values: UNSET_ON, live: true },
    Item { var: "VICTORY_WALK_SCALE", label: "WALK KEY STICK SPEED", values: &[("", "0.40 (DEFAULT)"), ("0.25", "0.25 (SLOW)"), ("0.55", "0.55"), ("0.7", "0.70 (BRISK)")], live: true },
    Item { var: "VICTORY_MENU_MOUSE", label: "MOUSE IN GAME MENUS & MAP", values: DEFAULT_ON_OFF, live: false },
    Item { var: "VICTORY_WHEEL_SENS", label: "RADIAL WHEEL SENSITIVITY", values: &[("", "0.008 (DEFAULT)"), ("0.004", "0.004"), ("0.012", "0.012"), ("0.016", "0.016")], live: true },
    Item { var: "VICTORY_WHEEL_SCROLL_INVERT", label: "INVERT WHEEL SCROLL", values: UNSET_ON, live: true },
    Item { var: "VICTORY_MAP_DRAG_SENS", label: "MAP DRAG SENSITIVITY", values: &[("", "2.5 (DEFAULT)"), ("1.0", "1.0"), ("1.75", "1.75"), ("3.5", "3.5"), ("5.0", "5.0")], live: true },
    Item { var: "VICTORY_MAP_DRAG_INVERT", label: "INVERT MAP DRAG", values: UNSET_ON, live: true },
    Item { var: "VICTORY_KEY_STICK_MENU", label: "MAP KEY SPEED", values: &[("0.25", "0.25"), ("0.4", "0.4"), ("", "0.5 (DEFAULT)"), ("0.75", "0.75"), ("1", "1 (FULL)")], live: true },
    Item { var: "VICTORY_IME_ENGLISH", label: "ENGLISH KEYBOARD (NO IME)", values: UNSET_ON, live: false },
    Item { var: "VICTORY_DUALSENSE", label: "DUALSENSE HID READER", values: &[("", "AUTO"), ("1", "ALONGSIDE XINPUT"), ("0", "OFF")], live: false },
    Item { var: "VICTORY_DS_TRIGGERS", label: "DUALSENSE ADAPTIVE TRIGGERS", values: &[("", "OFF"), ("subtle", "SUBTLE"), ("medium", "MEDIUM"), ("1", "FULL"), ("3", "PRESET DEMO")], live: true },
    Item { var: "VICTORY_DS_LIGHTBAR", label: "DUALSENSE LIGHTBAR COLOUR", values: &[("", "DEFAULT"), ("vice", "VICE PINK"), ("cyan", "NEON CYAN"), ("amber", "AMBER"), ("red", "RED"), ("green", "MINT GREEN"), ("purple", "PURPLE"), ("white", "WHITE"), ("off", "OFF")], live: true },
    Item { var: "VICTORY_GENERIC_PADS", label: "GENERIC HID GAMEPADS", values: DEFAULT_ON_OFF, live: false },
    Item { var: "VICTORY_MENU_PAD", label: "CONTROLLER F1 MENU ACCESS", values: &[("", "OFF"), ("menu", "WHILE OPEN ONLY"), ("1", "L3 + R3 & OPEN")], live: false },

    // --- VISUALS & LIVE GAME GRAPHICS ---
    Item { var: PERF_PRESET, label: "FAST CITY PERFORMANCE PRESET", values: &[("", "OFF"), ("1", "ON (REVERSIBLE)")], live: true },
    Item { var: "VICTORY_TEXTURE_DROP", label: "STREAMED TEXTURE MIP DROP", values: &[("", "FULL QUALITY"), ("1", "-1 MIP (FAST)"), ("2", "-2 MIPS (LOW VRAM)")], live: true },
    Item { var: "VICTORY_TEXTURE_MAX", label: "MAX TEXTURE SIZE (TEXELS)", values: &[("", "UNLIMITED"), ("4096", "4096"), ("2048", "2048"), ("1024", "1024")], live: false },
    Item { var: "VICTORY_KEEP_GAME_TAA", label: "KEEP GAME TAA WITH DLSS/FSR", values: UNSET_ON, live: true },
    Item { var: "VICTORY_FSR_AUTO_EXPOSURE", label: "FSR AUTO-EXPOSURE", values: DEFAULT_ON_OFF, live: false },
    Item { var: "VICTORY_FSR_PRE_EXPOSURE", label: "FSR PRE-EXPOSURE OVERRIDE", values: &[("", "GAME DEFAULT"), ("0.25", "0.25"), ("0.5", "0.5"), ("0.75", "0.75"), ("1.0", "1.0"), ("1.5", "1.5"), ("2.0", "2.0")], live: true },
    Item { var: "VICTORY_AMBIENT", label: "LIGHT ESTIMATE", values: &[("0.8", "0.8"), ("1", "1"), ("0.5", "0.5"), ("", "OFF")], live: false },
    Item { var: "VICTORY_SHADOW_LIFT", label: "GRAY SHADOW LIFT", values: &[("0", "0% (OFF)"), ("0.03", "10%"), ("0.06", "20%"), ("0.09", "30%"), ("0.12", "40%"), ("0.15", "50%"), ("0.18", "60%"), ("0.21", "70%"), ("0.24", "80%"), ("0.27", "90%"), ("0.3", "100% (MAX)")], live: true },
    Item { var: "VICTORY_EXPOSURE", label: "EXPOSURE", values: &[("-1", "-1 EV"), ("-0.5", "-0.5 EV"), ("0", "0 (OFF)"), ("0.5", "+0.5 EV"), ("1", "+1 EV")], live: true },
    Item { var: "VICTORY_PROBE_NEUTRAL", label: "NEUTRAL PROBE LIGHT", values: &[("0.3", "ON"), ("0", "OFF")], live: false },
    Item { var: "VICTORY_AMBIENT_SPECULAR", label: "REFLECTION ESTIMATE", values: ON_UNSET, live: false },
    Item { var: "VICTORY_AMBIENT_AIR", label: "FOG CAP", values: &[("1", "1"), ("1.5", "1.5"), ("2", "2"), ("", "NONE")], live: false },
    Item { var: RT, label: "RAY TRACING", values: &[("off", "OFF"), ("software", "SOFTWARE"), ("hardware", "HARDWARE")], live: false },
    Item { var: "VICTORY_WATER_LIGHT", label: "WATER LIGHT", values: UNSET_ON, live: false },
    Item { var: "VICTORY_NO_VIGNETTE", label: "VIGNETTE", values: EFFECT, live: false },
    Item { var: "VICTORY_NO_AIM_VIGNETTE", label: "AIM AND SPEED VIGNETTE", values: EFFECT, live: false },
    Item { var: "VICTORY_NO_SCREEN_GRADIENT", label: "DARK SCREEN EDGES", values: EFFECT, live: false },
    Item { var: "VICTORY_NO_SCREEN_OVERLAY", label: "SCREEN OVERLAY", values: EFFECT, live: false },
    Item { var: "VICTORY_NO_LENS_FLARE", label: "LENS FLARE", values: EFFECT, live: false },
    Item { var: "VICTORY_NO_DOF", label: "DEPTH OF FIELD", values: EFFECT, live: false },
    Item { var: "VICTORY_SKIP_BINK", label: "SKIP INTRO VIDEOS", values: UNSET_ON, live: false },
    Item { var: "VICTORY_SKIP_TO_IIS", label: "SKIP TO TITLE SCREEN", values: UNSET_ON, live: false },
    Item { var: "VICTORY_GAME_TAA", label: "GAME ANTI-ALIASING (TAA)", values: GAME_OFF_LOW_HIGH, live: true },
    Item { var: "VICTORY_GAME_RENDER_SCALE", label: "GAME INTERNAL RENDER SCALE", values: &[("", "GAME DEFAULT"), ("50", "50%"), ("67", "67%"), ("75", "75%"), ("85", "85%"), ("100", "100%")], live: true },
    Item { var: "VICTORY_GAME_GAMMA", label: "GAME GAMMA", values: &[("", "GAME DEFAULT"), ("18", "1.8"), ("20", "2.0"), ("22", "2.2"), ("24", "2.4")], live: true },
    Item { var: "VICTORY_GAME_MOTION_BLUR", label: "GAME MOTION BLUR", values: GAME_BOOL_OFF_ON, live: true },
    Item { var: "VICTORY_GAME_MOTION_BLUR_LIMIT", label: "GAME MOTION BLUR LIMIT", values: &[("", "GAME DEFAULT"), ("0", "0.0 (OFF)"), ("0.5", "0.5"), ("1", "1.0")], live: true },
    Item { var: "VICTORY_GAME_MOTION_BLUR_SCALE", label: "GAME MOTION BLUR STRENGTH", values: &[("", "GAME DEFAULT"), ("0", "0.0 (OFF)"), ("0.25", "0.25"), ("0.5", "0.5"), ("1", "1.0")], live: true },
    Item { var: "VICTORY_GAME_SUN_SHADOWS", label: "GAME SUN SHADOWS", values: GAME_QUALITY_4, live: true },
    Item { var: "VICTORY_GAME_LOCAL_SHADOWS", label: "GAME LOCAL SHADOWS", values: GAME_QUALITY_4, live: true },
    Item { var: "VICTORY_GAME_SOFT_SHADOWS", label: "GAME SOFT SHADOWS", values: &[("", "GAME DEFAULT"), ("0", "SHARP"), ("1", "SOFT"), ("2", "SOFTER"), ("3", "ULTRA")], live: true },
    Item { var: "VICTORY_GAME_GI", label: "GAME GLOBAL ILLUMINATION", values: GAME_QUALITY_4, live: true },
    Item { var: "VICTORY_GAME_LIGHTING", label: "GAME LIGHTING QUALITY", values: GAME_QUALITY_4, live: true },
    Item { var: "VICTORY_GAME_REFLECTIONS", label: "GAME REFLECTIONS", values: GAME_QUALITY_4, live: true },
    Item { var: "VICTORY_GAME_MIRRORS", label: "GAME MIRROR QUALITY", values: GAME_QUALITY_4, live: true },
    Item { var: "VICTORY_GAME_VOLUMETRICS", label: "GAME VOLUMETRIC FOG & CLOUDS", values: GAME_QUALITY_4, live: true },
    Item { var: "VICTORY_GAME_WATER", label: "GAME WATER QUALITY", values: GAME_QUALITY_4, live: true },
    Item { var: "VICTORY_GAME_WATER_SSR", label: "GAME WATER REFLECTIONS (SSR)", values: GAME_BOOL_ON_OFF, live: true },
    Item { var: "VICTORY_GAME_PARTICLES", label: "GAME PARTICLES", values: GAME_QUALITY_4, live: true },
    Item { var: "VICTORY_GAME_SSS", label: "GAME SUBSURFACE SCATTERING", values: GAME_OFF_LOW_HIGH, live: true },
    Item { var: "VICTORY_GAME_TESSELLATION", label: "GAME TESSELLATION", values: &[("", "GAME DEFAULT"), ("0", "OFF"), ("1", "MEDIUM"), ("2", "HIGH"), ("3", "ULTRA")], live: true },
    Item { var: "VICTORY_GAME_SSRO_SAMPLES", label: "GAME SCREEN-SPACE SAMPLES", values: GAME_QUALITY_3, live: true },
    Item { var: "VICTORY_GAME_LOD_SCALE", label: "GAME WORLD LOD DISTANCE", values: &[("", "GAME DEFAULT"), ("0.5", "0.5X (FAST CITY)"), ("0.75", "0.75X"), ("1", "1.0X"), ("1.25", "1.25X"), ("1.5", "1.5X"), ("2", "2.0X")], live: true },
    Item { var: "VICTORY_GAME_GRASS_LOD", label: "GAME GRASS DENSITY / LOD", values: &[("", "GAME DEFAULT"), ("0.25", "0.25X (FAST)"), ("0.5", "0.5X"), ("0.75", "0.75X"), ("1", "1.0X"), ("1.5", "1.5X"), ("2", "2.0X")], live: true },
    Item { var: "VICTORY_GAME_SMALL_CULL", label: "GAME SMALL OBJECT CULLING", values: &[("", "GAME DEFAULT"), ("0.5", "0.5X (MORE DETAIL)"), ("0.75", "0.75X"), ("1", "1.0X"), ("1.5", "1.5X (FASTER)"), ("2", "2.0X (FAST CITY)")], live: true },
    Item { var: "VICTORY_GAME_TREES", label: "GAME TREE QUALITY", values: GAME_QUALITY_4, live: true },
    Item { var: "VICTORY_GAME_IMPOSTERS", label: "GAME DISTANT IMPOSTERS", values: GAME_QUALITY_3, live: true },
    Item { var: "VICTORY_GAME_VEHICLE_LOD", label: "GAME VEHICLE LOD DISTANCE", values: &[("", "GAME DEFAULT"), ("0.5", "0.5X (FAST CITY)"), ("0.75", "0.75X"), ("1", "1.0X"), ("1.5", "1.5X"), ("2", "2.0X")], live: true },
    Item { var: "VICTORY_GAME_VEHICLE_HD", label: "GAME HD TRAFFIC VEHICLES", values: &[("", "GAME DEFAULT"), ("0", "OFF (FAST CITY)"), ("1", "MEDIUM"), ("2", "HIGH")], live: true },
    Item { var: "VICTORY_GAME_DECALS", label: "GAME DECAL QUALITY", values: GAME_QUALITY_4, live: true },
    Item { var: "VICTORY_GAME_DEEP_SURFACE", label: "GAME DEEP SURFACE DETAIL", values: GAME_OFF_LOW_HIGH, live: true },
    Item { var: "VICTORY_GAME_POM", label: "GAME PARALLAX OCCLUSION", values: GAME_OFF_LOW_HIGH, live: true },
    Item { var: "VICTORY_GAME_MIP_BIAS", label: "GAME TEXTURE MIP BIAS", values: &[("", "GAME DEFAULT"), ("-1", "-1.0 (SHARPER)"), ("-0.5", "-0.5"), ("0", "0.0"), ("0.5", "+0.5"), ("1", "+1.0 (FASTER)")], live: true },

    // --- ENGINE, MEMORY & RAY TRACING ---
    Item { var: NV_HEAP, label: "NVIDIA SHADER HEAP", values: &[("", "")], live: false },
    Item { var: CVV, label: "NVAPI CPU-VISIBLE VRAM", values: UNSET_ON, live: false },
    Item { var: "VICTORY_GAME_RT_SUN_SHADOWS", label: "GAME RT SUN SHADOWS", values: GAME_OFF_LOW_HIGH, live: true },
    Item { var: "VICTORY_GAME_RT_LOCAL_SHADOWS", label: "GAME RT LOCAL SHADOWS", values: GAME_OFF_LOW_HIGH, live: true },
    Item { var: "VICTORY_GAME_RT_MOVING_SHADOWS", label: "GAME RT MOVING SHADOWS", values: GAME_BOOL_OFF_ON, live: true },
    Item { var: "VICTORY_GAME_BVH_QUALITY", label: "GAME RT BVH QUALITY", values: GAME_QUALITY_3, live: true },
    Item { var: "VICTORY_GAME_ASYNC_COMPUTE", label: "GAME ASYNC COMPUTE", values: GAME_BOOL_ON_OFF, live: true },
    Item { var: "VICTORY_GAME_VRS", label: "GAME VARIABLE RATE SHADING", values: GAME_BOOL_ON_OFF, live: true },
    Item { var: "VICTORY_HW_RT_BLAS_MB", label: "HW RT BLAS VRAM BUDGET (MB)", values: &[("", "AUTO TIER"), ("1536", "1536"), ("2048", "2048"), ("2560", "2560"), ("3072", "3072"), ("4096", "4096")], live: false },
    Item { var: "VICTORY_VRAM_BUDGET_MB", label: "VRAM BUDGET OVERRIDE (MB)", values: &[("", "AUTO (DXGI)"), ("6144", "6144 (8 GB)"), ("8192", "8192 (10 GB)"), ("10240", "10240 (12 GB)"), ("12288", "12288 (16 GB)"), ("16384", "16384 (20+ GB)"), ("20480", "20480 (24 GB)")], live: false },
    Item { var: "VICTORY_TEXTURE_SOFT_MB", label: "TEXTURE SOFT CACHE (MB)", values: &[("", "3000 (DEFAULT)"), ("2000", "2000"), ("4000", "4000"), ("6000", "6000"), ("8000", "8000")], live: false },
    Item { var: "VICTORY_HOST_RAM_FLOOR_MB", label: "FREE SYSTEM RAM FLOOR (MB)", values: &[("", "768 (DEFAULT)"), ("512", "512"), ("1024", "1024"), ("1536", "1536"), ("2048", "2048")], live: false },
    Item { var: "VICTORY_REAPER_MB", label: "VRAM REAPER BUDGET (MB/FRAME)", values: &[("", "512 (DEFAULT)"), ("192", "192"), ("256", "256"), ("1024", "1024")], live: false },
    Item { var: "VICTORY_LOW_MEMORY", label: "SYSTEM RAM TRIMMING", values: &[("", "AUTO"), ("1", "AGGRESSIVE (LOW RAM)"), ("0", "KEEP ALL")], live: false },
    Item { var: "VICTORY_KEEP_GRAPHICS_PIPELINES", label: "KEEP GRAPHICS PIPELINES", values: UNSET_ON, live: false },
    Item { var: "VICTORY_LIBRARY_KEEP_MB", label: "PIPELINE LIBRARY CAP (MB)", values: &[("", "DEFAULT"), ("1024", "1024"), ("2048", "2048"), ("4096", "4096")], live: false },
    Item { var: "VICTORY_DSTORAGE_WORKERS", label: "DIRECTSTORAGE WORKERS", values: &[("", "AUTO"), ("2", "2"), ("4", "4"), ("6", "6"), ("8", "8")], live: false },
    Item { var: "VICTORY_AUDIO_LOCK", label: "LOCK AUDIO HEAP IN RAM", values: UNSET_ON, live: false },
    Item { var: "VICTORY_AUDIO_MIX_GUARD", label: "AUDIO STREAM-LOCK GUARD", values: DEFAULT_ON_OFF, live: false },
    Item { var: "VICTORY_TRAINER", label: "EXTERNAL TRAINER PAGE", values: UNSET_ON, live: false },
    Item { var: "VICTORY_MODS", label: "LOAD MOD DLLS / ASI", values: DEFAULT_ON_OFF, live: false },
    Item { var: "VICTORY_LEAVE_OUT", label: "FACE RELOCATION AND HEAT HAZE", values: &[("02384a60fda6f2d0,731a39171b568298", "LEFT OUT"), ("", "RUN (SLOWER, SMEARS)")], live: false },
    Item { var: "VICTORY_EARLY_DEPTH", label: "EARLY DEPTH TEST", values: ON_UNSET, live: false },
    Item { var: "VICTORY_RECHECK_LONG", label: "LATE TEXTURE RECHECKS", values: DEFAULT_ON_OFF, live: false },
    Item { var: "VICTORY_COMPILER_GUARD", label: "DRIVER COMPILER CRASH GUARD", values: DEFAULT_ON_OFF, live: false },
    Item { var: "VICTORY_DEFER_DISCARDS", label: "DEFER PIXEL DISCARDS (RDNA2)", values: UNSET_ON, live: false },
    Item { var: "VICTORY_WC_NO_BACK", label: "SKIP BIG COPY-BACKS", values: ON_UNSET, live: false },
    Item { var: "VICTORY_SOFT_VIEWS", label: "SOFT VIEWS (NO CUT FREEZES)", values: &[("copies", "ON"), ("", "OFF")], live: false },
    Item { var: "VICTORY_TEXTURE_NO_WAIT", label: "TEXTURE NO WAIT", values: ON_UNSET, live: false },
    Item { var: "VICTORY_PAINTED_EVERY", label: "REPAINTED TEXTURES", values: &[("", "OFF"), ("1", "EVERY FRAME"), ("4", "EVERY 4 FRAMES")], live: false },
    Item { var: "VICTORY_RELAY", label: "RELAY (SPEED, TRIANGLES)", values: STAGES, live: false },
    Item { var: "VICTORY_CARD_STEPS", label: "CARD STEPS", values: STAGES, live: false },
    Item { var: "VICTORY_PLACED_FILLS", label: "CONSTANTS AFTER PLACED COPIES", values: UNSET_ON, live: false },
    Item { var: "VICTORY_NARROW_BARRIERS", label: "NARROW GPU BARRIERS", values: UNSET_ON, live: false },
    Item { var: "VICTORY_INDIRECT_BATCH", label: "INDIRECT BATCH", values: STAGES, live: false },
    Item { var: "VICTORY_CARD_BUFFERS_MIN_KB", label: "CARD COMPARES FROM (KB)", values: &[("64", "64"), ("1024", "1024")], live: false },
    Item { var: "VICTORY_PORT_CONSTANTS", label: "CONSTANTS HEAP IN PLACE", values: &[("", "AUTO (ON ON AMD CARDS)"), ("1", "ON"), ("0", "OFF")], live: false },
    Item { var: "VICTORY_THIN", label: "THIN LISTS", values: ON_UNSET, live: false },
    Item { var: "VICTORY_JOIN_PARTS", label: "JOIN PARTS", values: &[("8", "8"), ("", "1 (OFF)")], live: false },
    Item { var: "VICTORY_ASYNC_SUBMIT", label: "ASYNC SUBMIT (FRAME GEN WITHOUT THIN)", values: UNSET_ON, live: false },
];

fn about_item(var: &str) -> [&'static str; 3] {
    match var {
        "VICTORY_ADVISOR" => [
            "A LINE AT THE TOP SAYS WHAT HOLDS THE FRAME RATE BACK",
            "(THE CARD, THE CPU, SHADERS STILL BEING MADE) AND WHAT",
            "MAY HELP. F2 TURNS IT ON OR OFF WHILE YOU PLAY.",
        ],
        DLSS => [
            "NVIDIA DLSS: THE GAME DRAWS A SMALLER PICTURE AND DLSS",
            "UPSCALES IT. QUALITY LOOKS BEST, PERFORMANCE IS FASTER.",
            "NEEDS AN RTX CARD. OFF: THE PICTURE AS THE GAME DRAWS IT.",
        ],
        FSR => [
            "AMD FIDELITYFX SUPER RESOLUTION: UPSCALES A SMALLER",
            "SCENE ON CARDS WITHOUT DLSS (AMD, INTEL, NVIDIA GTX).",
            "QUALITY LOOKS BEST. NATIVE AA KEEPS NATIVE RESOLUTION.",
        ],
        DITTO_UPSCALE => [
            "EXTERNAL DITTOSR UPSCALER (AMD_FIDELITYFX_DX12.DLL) IN",
            "DITTOSR\\ BESIDE VICTORY.EXE OR VICTORY_DITTOSR_PATH.",
            "REPLACES DLSS/AMD FSR AT THE NEXT START WHEN ON.",
        ],
        FRAMEGEN => [
            "ADDS FRAMES BETWEEN REAL FRAMES: 2X-6X DLSS (RTX 40/50),",
            "2X FSR 3/4 (AMD), 2X-6X MVFG (ANY GPU, NO SDK NEEDED),",
            "OR 2X DITTOSR (EXTERNAL DLL). LIVE ONCE ARMED.",
        ],
        "VICTORY_MENU_FG_TYPE" => [
            "DLSS (RTX 40/50), FSR 3/4 (AMD), MVFG (2X-6X ON ANY GPU,",
            "NO DLLS), OR DITTOSR (2X, DITTOSR\\AMD_FIDELITYFX_DX12.DLL",
            "WITH FRAME_GEN=1 & MENU_KEY=0 IN DITTOSR.INI).",
        ],
        "VICTORY_MOVIE_GATE" => [
            "ON: FRAME GENERATION PAUSES WHILE THE GAME PLAYS A MOVIE.",
            "IN THE WORLD THE GAME WORKS ON A MOVIE NEARLY EVERY FRAME,",
            "SO ON MAY LEAVE FRAME GENERATION OFF THE WHOLE TIME.",
        ],
        "VICTORY_MENU_FPS" => [
            "THE MOST FRAMES A SECOND SHOWN. 30 IS WHAT THE GAME RUNS",
            "AT ON THE CONSOLE. A CAP KEEPS FRAMES EVEN AND THE CARD",
            "COOLER. NONE: AS MANY AS THE PC MAKES.",
        ],
        REFLEX => [
            "CUTS INPUT LAG BY PACING CPU SUBMISSION TO THE GPU AND",
            "BYPASSING EXTRA FRAME QUEUEING. HELPS GPU-BOUND PLAY,",
            "RAY TRACING AND FRAME GEN. BOOST KEEPS GPU CLOCKS UP.",
        ],
        "VICTORY_FPS_LINE" => [
            "THE LINE AT THE TOP OF THE SCREEN WITH THE FRAME RATE",
            "AND THE TIME EACH FRAME TAKES.",
            "",
        ],
        "VICTORY_PANEL" => [
            "A PANEL OF NUMBERS: FRAME TIMES, CARD AND MEMORY USE,",
            "WHAT WAS SKIPPED OR IS WAITED FOR. F3 TURNS IT ON OR",
            "OFF WHILE YOU PLAY.",
        ],
        "VICTORY_FULLSCREEN" => [
            "ON: THE GAME FILLS THE SCREEN IN A WINDOW WITH NO BORDER.",
            "OFF: A NORMAL WINDOW YOU CAN MOVE AND RESIZE.",
            "",
        ],
        "VICTORY_CONTROLS" => [
            "AUTO: CONTROLLER PROMPTS, KEYBOARD ONES WHEN MOUSE AND",
            "KEYBOARD IS ON. GAMEPAD, DUALSENSE: CONTROLLERS ONLY.",
            "KEYBOARD: THE GAME ALWAYS SEES THE KEYBOARD AND MOUSE.",
        ],
        "VICTORY_MOUSE_CAPTURE" => [
            "ON: THE MOUSE STAYS IN THE GAME WINDOW AND ITS POINTER",
            "IS HIDDEN WHILE YOU PLAY. OFF: THE POINTER STAYS FREE.",
            "",
        ],
        "VICTORY_MNK" => [
            "ON: PLAY WITH A KEYBOARD AND MOUSE (THE KEYS ARE IN KEY",
            "BINDINGS), AND THE GAME SHOWS KEYBOARD PROMPTS.",
            "OFF: CONTROLLERS ONLY, WITH CONTROLLER PROMPTS.",
        ],
        BINDS => [
            "ENTER OPENS THE LIST OF ACTIONS AND THEIR KEYS, TO PUT",
            "ANOTHER KEY OR MOUSE BUTTON ON ONE. NEEDS MOUSE AND",
            "KEYBOARD ON.",
        ],
        HUD_SIDE => [
            "WHERE THE FRAME-RATE LINE AND THE STATS PANEL SIT: THE",
            "TOP LEFT CORNER, OR THE TOP RIGHT IF THE GAME SHOWS",
            "SOMETHING OF ITS OWN ON THE LEFT.",
        ],
        "VICTORY_VEHICLE_AUTO_CENTER" => [
            "OFF: CAMERA STAYS WHERE YOU AIMED IT IN VEHICLES.",
            "AUTO: HOLDS CAMERA FOR 1.5S AFTER MOUSE MOVE, THEN CENTERS.",
            "ON: STOCK AUTO-CENTER. ALSO CYCLED LIVE WITH F8.",
        ],
        FIRST_PERSON => [
            "THE GAME'S NATIVE FIRST-PERSON CAMERA (ON FOOT AND IN",
            "VEHICLES). ALSO TOGGLED LIVE WITH F5.",
            "APPLIES LIVE AND SAVES WITHOUT RESTARTING.",
        ],
        "VICTORY_KEY_STICK_MENU" => [
            "HOW FAR THE KEYS PUSH THE STICK IN THE MAP AND MENUS, SO",
            "WASD MOVES THE SELECTION SLOWER. 1 IS FULL SPEED, AS THE",
            "GAME HAS IT. DEFAULT 0.5. ON FOOT KEYS ARE NOT CHANGED.",
        ],
        "VICTORY_IME_ENGLISH" => [
            "ON: AN ENGLISH KEYBOARD LAYOUT IS USED IN THE GAME",
            "WINDOW, SO ANOTHER LANGUAGE INPUT DOES NOT TAKE THE KEYS.",
            "",
        ],
        ADAPTER => [
            "WHICH GRAPHICS CARD RUNS THE GAME, ON A PC WITH MORE",
            "THAN ONE. AUTO LETS WINDOWS AND THE GAME PICK.",
            "",
        ],
        "VICTORY_MENU_CONSOLE" => [
            "WHICH CONSOLE THE GAME RUNS AS. SERIES X: MORE DETAIL AT",
            "A BIGGER SIZE. SERIES S: LESS DETAIL, SMALLER, FASTER ON",
            "SMALLER CARDS.",
        ],
        X_RES => [
            "THE SIZE THE GAME DRAWS AT AS A SERIES X. SMALLER IS",
            "FASTER. 1080P TO 1440P: DRAWN AT 1080P, SHOWN AT 1440P.",
            "",
        ],
        S_RES => ABOUT_S_RES,
        S_OUT => [
            "THE PICTURE'S SIZE. LARGER NEEDS DLSS, NEXT START.",
            "3840X2160 (ULTRA PERF) MAY STRUGGLE OR CRASH ON CARDS",
            "UNDER 10 GB: IT USED 5.6 GB IN A SHORT TEST.",
        ],
        "VICTORY_DLSS_PRESET" => [
            "THE DLSS MODEL THAT UPSCALES. DEFAULT: THE ONE THE GAME",
            "SHIPS WITH. AUTO: WHAT NVIDIA ADVISES FOR THE DLSS MODE.",
            "OR PICK ONE YOURSELF.",
        ],
        "VICTORY_AMBIENT" => [
            "LIGHT FOR PLACES THE GAME LIGHTS WITH ITS RAY TRACING,",
            "MADE WITHOUT IT. HIGHER IS BRIGHTER IN SHADE.",
            "OFF: NONE, SO ROOMS AND SHADOWS ARE DARKER.",
        ],
        "VICTORY_PROBE_NEUTRAL" => [
            "ON: PLAIN GRAY LIGHT WHERE THE LIGHT ESTIMATE HAS NONE,",
            "IN PLACE OF A COLOURED CAST. NO EFFECT WITH RAY TRACING",
            "ON OR LIGHT ESTIMATE OFF.",
        ],
        "VICTORY_AMBIENT_SPECULAR" => [
            "ON: REFLECTIONS GET A STAND-IN FOR WHAT THEY WOULD SHOW,",
            "IN PLACE OF THE SKY. IT CAN TAKE ODD COLOURS: OFF IF",
            "REFLECTIONS LOOK WRONG.",
        ],
        "VICTORY_AMBIENT_AIR" => [
            "THE MOST LIGHT THE FOG AND HAZE MAY HAVE. LOWER KEEPS",
            "FOG FROM GLOWING TOO BRIGHT. NONE: AS THE GAME MAKES IT.",
            "",
        ],
        RT => [
            "OFF: LIGHT ESTIMATE STANDS IN. SOFTWARE: COMPUTE BVH.",
            "HARDWARE: DXR 1.1 RAY CORES (CLEARS SOFTWARE BVH).",
            "WHEN DIFFERENT FROM THIS RUN, SHOWS (NOW: ...).",
        ],
        NV_HEAP => [
            "NVIDIA DRIVER SHADER HEAP (0X001ABC0F) FOR VICTORY.EXE.",
            "DEFAULT 512 MB CAN HANG UNDER HEAVY SHADERS OR RT.",
            "CLICK OR PRESS ENTER / A TO SET 2048 MB (ADMIN PROMPT).",
        ],
        CVV => [
            "NVIDIA NVAPI CPU-VISIBLE VRAM FALLBACK WHEN RESIZABLE",
            "BAR IS ON WITHOUT D3D12 GPU_UPLOAD (RTX 20 / WIN 10).",
            "OFF BY DEFAULT; APPLIES AT THE NEXT START.",
        ],
        "VICTORY_NO_VIGNETTE" => [
            "OFF: THE PICTURE'S VIGNETTE IS LEFT OUT.",
            "SHADERS ARE TRANSLATED AGAIN, ONCE.",
            "",
        ],
        "VICTORY_NO_AIM_VIGNETTE" => [
            "OFF: NONE WHEN AIMING OR MOVING FAST; EXPOSURE STAYS.",
            "NEEDS THE 1.0.2.1 GAME EXECUTABLE.",
            "",
        ],
        "VICTORY_NO_SCREEN_GRADIENT" => [
            "OFF: TOP, BOTTOM AND SIDES ARE NOT DARKENED.",
            "SHADERS ARE TRANSLATED AGAIN, ONCE.",
            "",
        ],
        "VICTORY_NO_SCREEN_OVERLAY" => [
            "OFF: NO FULL-SCREEN TEXTURE OVER THE PICTURE.",
            "EXPERIMENT AGAINST A DARK BAND AT THE TOP.",
            "",
        ],
        "VICTORY_NO_LENS_FLARE" => [
            "OFF: NO LENS FLARE.",
            "NEEDS THE 1.0.2.1 GAME EXECUTABLE.",
            "",
        ],
        "VICTORY_NO_DOF" => [
            "OFF: NO BLUR OF WHAT IS NEARER OR FARTHER THAN FOCUS.",
            "SHADERS ARE TRANSLATED AGAIN, ONCE.",
            "",
        ],
        "VICTORY_WATER_LIGHT" => [
            "ON: THE WATER GETS THE LIGHT OF ITS OWN DEPTH. OFF: THE",
            "WATER IS DARKER AND BLUER, A LITTLE FASTER.",
            "",
        ],
        "VICTORY_LEAVE_OUT" => [
            "LEFT OUT: TWO STEPS OF THE GAME ARE SKIPPED, THE FACE",
            "RELOCATION AND THE HEAT HAZE. FASTER, AND THEY BROKE THE",
            "PICTURE ON SOME CARDS. RUN: THE GAME DOES BOTH.",
        ],
        "VICTORY_EARLY_DEPTH" => [
            "ON: PIXELS HIDDEN BEHIND OTHERS ARE DROPPED BEFORE THEY",
            "ARE COLOURED, AS ON THE CONSOLE. FASTER. OFF IS FOR",
            "TESTS.",
        ],
        "VICTORY_WC_NO_BACK" => [
            "ON: WHAT SHADERS WRITE INTO BIG BUFFERS STAYS ON THE",
            "CARD, NOT COPIED BACK TO THE PC EACH FRAME. FASTER.",
            "OFF ONLY TO TEST A MISSING PART OF THE PICTURE.",
        ],
        "VICTORY_SOFT_VIEWS" => [
            "ON: MEMORY THE GAME MAPS TWICE IS KEPT AS COPIES, NOT",
            "AS WINDOWS VIEWS, WHICH FROZE THE GAME AT CUTS.",
            "",
        ],
        "VICTORY_TEXTURE_NO_WAIT" => [
            "ON: A TEXTURE STILL LOADING IS SHOWN WITH WHAT IS THERE,",
            "NOT WAITED FOR. FEWER STALLS, A BLURRY TEXTURE FOR A",
            "MOMENT.",
        ],
        "VICTORY_PAINTED_EVERY" => [
            "TEXTURES THE GAME PAINTS AGAIN WITHOUT SAYING SO ARE",
            "LOOKED AT THIS OFTEN. OFTENER SHOWS CHANGES SOONER,",
            "BUT COSTS TIME. OFF: THE USUAL CHECKS.",
        ],
        "VICTORY_RELAY" => [
            "SENDS THE DRAWING OF THE GAME TO THE CARD FROM A THREAD",
            "OF OURS. HIGHER STAGES ARE FASTER, AND MAY SHOW BROKEN",
            "TRIANGLES ON SOME PCS: LOWER IT IF THEY DO.",
        ],
        "VICTORY_CARD_STEPS" => [
            "STEPS THAT WAITED FOR THE CARD ON THE CPU ARE DONE ON THE",
            "CARD IN ORDER. HIGHER STAGES ARE FASTER: LOWER IT IF",
            "THE PICTURE BREAKS.",
        ],
        "VICTORY_PLACED_FILLS" => [
            "ON: A FILL THAT READS WHAT A COPY JUST WROTE TAKES IT",
            "FROM THE CARD, NOT AFTER A WAIT. FASTER ON SOME PCS.",
            "",
        ],
        "VICTORY_NARROW_BARRIERS" => [
            "ON: THE WAITS BETWEEN GPU WORK COVER ONLY WHAT IS USED,",
            "NOT EVERYTHING. CAN BE FASTER. A TEST: OFF IF THE",
            "PICTURE BREAKS.",
        ],
        "VICTORY_INDIRECT_BATCH" => [
            "DRAWS THE GAME HAS THE CARD WORK OUT ARE SENT IN BATCHES.",
            "HIGHER STAGES BATCH MORE: FASTER. LOWER IT IF PARTS OF",
            "THE PICTURE GO MISSING.",
        ],
        "VICTORY_CARD_BUFFERS_MIN_KB" => [
            "THE SMALLEST GAME BUFFER CHECKED FOR CHANGES ON THE CARD",
            "IN PLACE OF THE CPU. 64 CHECKS MORE OF THEM THERE: LESS",
            "CPU TIME, MORE CARD MEMORY.",
        ],
        "VICTORY_PORT_CONSTANTS" => [
            "ON: THE SMALL GRAPHICS HEAP OF THE GAME LIVES IN CARD",
            "MEMORY IN PLACE, NOT AS COPIES. AUTO: ON AMD CARDS,",
            "WHERE IT WAS FASTER. OFF IF THE PICTURE BREAKS.",
        ],
        "VICTORY_THIN" => [
            "ON: THE DRAWING CALLS OF THE GAME ARE RECORDED ON OUR",
            "THREADS. USUALLY FASTER. FRAME GENERATION NEEDS IT, OR",
            "ASYNC SUBMIT.",
        ],
        "VICTORY_JOIN_PARTS" => [
            "HOW MANY PARTS OF THE GAME WORK ARE SENT TO THE CARD AS",
            "ONE. 8 SENDS FEWER, BIGGER PIECES: LESS CPU TIME.",
            "",
        ],
        "VICTORY_ASYNC_SUBMIT" => [
            "ON: WORK FOR THE CARD IS SENT FROM A THREAD OF OURS, IN",
            "ORDER. LETS FRAME GENERATION RUN WITH THIN LISTS OFF.",
            "",
        ],
        MFG => ABOUT_MFG,
        FORCE_MFG => ABOUT_FORCE_MFG,
        "VICTORY_SHADOW_LIFT" => ABOUT_SHADOW_LIFT,
        "VICTORY_EXPOSURE" => ABOUT_EXPOSURE,
        SHARPEN => [
            "SHARPENS THE PICTURE DLSS MAKES, BEFORE THE INTERFACE IS",
            "DRAWN. HIGHER IS SHARPER. ONLY WITH DLSS ON. APPLIES LIVE",
            "AND SAVES. ABOVE 1.0 GOES PAST THE FILTER'S OWN MOST.",
        ],
        SHARPENER => [
            "NIS FOLLOWS EDGES. CAS SHARPENS FINE TEXTURE TOO. AMOUNT",
            "IS SHARPEN AMOUNT. CAS ONLY WORKS ON A PICTURE OF 8-BIT",
            "COLOUR (THE PRESENTED SCENE); ELSE NIS. LIVE, SAVED.",
        ],
        "VICTORY_FRAMEGEN_HUDLESS" => [
            "ON: SEPARATES THE SCENE BEFORE THE INTERFACE SO GENERATED",
            "FRAMES DO NOT WARP HUD TEXT OR MINIMAP EDGES.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_FG_PACE_MADE" => [
            "PACES SYNTHESIZED FRAMES EVENLY ACROSS EACH RENDERED",
            "INTERVAL TO PREVENT BURST DELIVERY.",
            "AUTO: ENABLED WHEN HELPFUL FOR THE ACTIVE BACKEND.",
        ],
        "VICTORY_FG_LIMIT_FPS" => [
            "TARGET DISPLAYED FPS CEILING WHEN FRAME GENERATION IS ON.",
            "AUTO FOLLOWS BASE WORKLOAD; UNCAPPED LETS IT RUN FREE.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_GAME_SYNC_INTERVAL" => [
            "OVERRIDES THE ENGINE'S OWN PRESENT SYNC INTERVAL LIVE:",
            "OFF (0), FULL REFRESH (1), OR HALF REFRESH (2).",
            "APPLIES IMMEDIATELY IN-GAME.",
        ],
        "VICTORY_REFLEX_SLEEP" => [
            "WHEN ON, CALLS SLREFLEXSLEEP EACH FRAME WHILE REFLEX IS",
            "ACTIVE. TURN OFF IF DRIVER SLEEP CAPS FPS BELOW REFRESH.",
            "APPLIES LIVE WITHOUT RESTARTING.",
        ],
        "VICTORY_UI_PCT" => [
            "SCALES THIS F1 MENU, F2 ADVISOR, AND F3 STATS OVERLAY.",
            "AUTO SCALES BY DISPLAY HEIGHT. APPLIES IMMEDIATELY.",
            "",
        ],
        "VICTORY_MENU_OPACITY" => [
            "SETS THE F1 MENU SURFACE TINT: DEFAULT OBSIDIAN, SOLID",
            "OLED BLACK, SOFT PLUM, OR MIDNIGHT.",
            "APPLIES IMMEDIATELY.",
        ],
        "VICTORY_FULLSCREEN_BARS" => [
            "ON: MASKS UNUSED PILLARBOX / LETTERBOX MARGINS CLEANLY",
            "IN BORDERLESS FIT MODE. OFF: LEAVES EDGES UNMASKED.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_TEARING" => [
            "ON: ENABLES DXGI ALLOW_TEARING FOR VRR / G-SYNC / FREESYNC",
            "AND LOWEST INPUT LATENCY. OFF: ENFORCES VSYNC.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_DARK_TITLE" => [
            "ON: USES WINDOWS DARK MODE CHROME ON THE WINDOW BORDER.",
            "APPLIES AT THE NEXT START.",
            "",
        ],
        "VICTORY_KEEP_AWAKE" => [
            "ON: PREVENTS WINDOWS FROM DIMMING THE DISPLAY OR SLEEPING",
            "DURING CUTSCENES AND GAMEPAD PLAY.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_HDR" => [
            "ENABLES NATIVE HDR10 OUTPUT (ST.2084 PQ / BT.2020) ON",
            "WINDOWS HDR DISPLAYS WITH PAPER-WHITE UI COMPOSITION.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_HDR_MAX_NITS" => [
            "PEAK LUMINANCE REPORTED TO THE GAME'S HDR TONEMAPPER.",
            "AUTO QUERIES YOUR MONITOR'S DXGI HDR METADATA.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_HDR_PAPER_WHITE" => [
            "BRIGHTNESS IN NITS OF THE GAME INTERFACE AND OVERLAYS",
            "WHEN HDR10 IS ON (150 NITS DEFAULT).",
            "APPLIES LIVE WITHOUT RESTARTING.",
        ],
        "VICTORY_HUD_PLACEMENT" => [
            "ON ULTRAWIDE DISPLAYS: CENTERED KEEPS THE HUD IN A 16:9",
            "SAFE ZONE; SCREEN EDGES PINS ELEMENTS TO OUTER CORNERS.",
            "APPLIES LIVE WITHOUT RESTARTING.",
        ],
        "VICTORY_HUD_SCALE" => [
            "SCALES THE GAME'S HUD ELEMENTS AROUND THEIR ANCHORS.",
            "APPLIES LIVE WITHOUT RESTARTING.",
            "",
        ],
        "VICTORY_PROMPTS" => [
            "WHICH CONTROLLER / KEYBOARD ICONS THE GAME DISPLAYS.",
            "AUTO FOLLOWS ACTIVE DEVICE (XBOX, PLAYSTATION, KEYBOARD).",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_NATIVE_MOUSE" => [
            "ON: DIRECT 1:1 RADIAN CAMERA AIMING WITHOUT STICK DEADZONE",
            "OR ACCELERATION CURVES (NEEDS MOUSE AND KEYBOARD ON).",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_KEYBOARD_DRIVING" => [
            "ENABLES DEDICATED DRIVER-ONLY HORN, RADIO, AND HEADLIGHT",
            "KEYS WHILE DRIVING A VEHICLE.",
            "APPLIES LIVE WITHOUT RESTARTING.",
        ],
        "VICTORY_LMB_MELEE" => [
            "ON: LEFT MOUSE CLICK THROWS PUNCHES / MELEE WHEN ON FOOT",
            "AND UNARMED, WHILE SHOOTING NORMALLY WHEN ARMED.",
            "APPLIES LIVE WITHOUT RESTARTING.",
        ],
        "VICTORY_MOUSE_SENS" => [
            "RAW RADIAN-PER-COUNT SENSITIVITY FOR NATIVE 1:1 MOUSE",
            "LOOK ([ AND ] ALSO STEP THIS IN-GAME).",
            "APPLIES LIVE WITHOUT RESTARTING.",
        ],
        "VICTORY_ADS_SENS" => [
            "MULTIPLIER APPLIED TO MOUSE LOOK WHILE AIMING DOWN SIGHTS",
            "WITH A WEAPON (1.0X = SAME AS HIPFIRE).",
            "APPLIES LIVE WITHOUT RESTARTING.",
        ],
        "VICTORY_MOUSE_INVERT_Y" => [
            "INVERTS VERTICAL MOUSE CAMERA PITCH.",
            "APPLIES LIVE WITHOUT RESTARTING.",
            "",
        ],
        "VICTORY_WALK_SCALE" => [
            "LEFT-STICK DEFLECTION WHEN HOLDING THE WALK KEY ON FOOT",
            "(0.40 DEFAULT = NATURAL WALKING PACE).",
            "APPLIES LIVE WITHOUT RESTARTING.",
        ],
        "VICTORY_MENU_MOUSE" => [
            "ON: LETS THE MOUSE HOVER, CLICK, DRAG, AND SCROLL INSIDE",
            "THE PAUSE MENU, PHONE, AND WORLD MAP.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_WHEEL_SENS" => [
            "MOUSE SENSITIVITY FOR SELECTING SLOTS ON THE WEAPON AND",
            "RADIO RADIAL WHEELS. APPLIES LIVE.",
            "",
        ],
        "VICTORY_WHEEL_SCROLL_INVERT" => [
            "INVERTS SCROLL-WHEEL DIRECTION IN RADIAL WHEELS & MENUS.",
            "APPLIES LIVE WITHOUT RESTARTING.",
            "",
        ],
        "VICTORY_MAP_DRAG_SENS" => [
            "PAN SPEED WHEN DRAGGING THE INTERACTIVE WORLD MAP WITH",
            "THE MOUSE. APPLIES LIVE WITHOUT RESTARTING.",
            "",
        ],
        "VICTORY_MAP_DRAG_INVERT" => [
            "INVERTS WORLD MAP MOUSE DRAG DIRECTION.",
            "APPLIES LIVE WITHOUT RESTARTING.",
            "",
        ],
        "VICTORY_DUALSENSE" => [
            "READS PLAYSTATION DUALSENSE / DUALSHOCK 4 PADS OVER USB",
            "OR BLUETOOTH HID. ALONGSIDE XINPUT READS BOTH TOGETHER.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_DS_TRIGGERS" => [
            "ADAPTIVE L2/R2 RESISTANCE AND RECOIL ON DUALSENSE PADS",
            "DRIVEN BY WEAPONS AND VEHICLES.",
            "APPLIES LIVE WITHOUT RESTARTING.",
        ],
        "VICTORY_DS_LIGHTBAR" => [
            "CUSTOM LED COLOUR ON DUALSENSE AND DUALSHOCK 4 PADS.",
            "DEFAULT LETS THE PAD / GAME DECIDE. APPLIES LIVE.",
            "",
        ],
        "VICTORY_GENERIC_PADS" => [
            "READS DIRECTINPUT / GENERIC USB & BLUETOOTH CONTROLLERS",
            "NOT LISTED BY XINPUT. APPLIES AT THE NEXT START.",
            "",
        ],
        "VICTORY_MENU_PAD" => [
            "ALLOWS D-PAD / A / B CONTROLLER NAVIGATION IN THIS MENU,",
            "AND OPTIONALLY L3 + R3 TO OPEN OR CLOSE IT.",
            "APPLIES AT THE NEXT START.",
        ],
        PERF_PRESET => [
            "ONE-CLICK CITY FPS BOOST: SETS UPSCALER TO PERFORMANCE",
            "AND DROPS STREAMED TEXTURES BY 1 MIP LIVE. TURNING IT",
            "OFF RESTORES YOUR EXACT PREVIOUS CHOICES.",
        ],
        "VICTORY_TEXTURE_DROP" => [
            "DROPS STREAMED WORLD TEXTURES BY 1 OR 2 MIP LEVELS LIVE:",
            "MAJOR VRAM AND STAGING RELIEF WHEN DRIVING FAST IN CITY.",
            "APPLIES IMMEDIATELY IN-GAME.",
        ],
        "VICTORY_TEXTURE_MAX" => [
            "CAPS MAXIMUM GPU TEXTURE DIMENSION AT STARTUP TO SAVE",
            "VRAM ON 8-12 GB CARDS (2048 OR 1024).",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_KEEP_GAME_TAA" => [
            "BY DEFAULT THE GAME'S BUILT-IN TAA IS BYPASSED WHEN DLSS",
            "OR PC FSR IS ON TO PREVENT DOUBLE-BLUR AND SAVE GPU TIME.",
            "ON RE-ENABLES IT LIVE.",
        ],
        "VICTORY_FSR_AUTO_EXPOSURE" => [
            "CONTROLS FIDELITYFX AUTO-EXPOSURE ON PC FSR UPSCALING.",
            "TURN OFF IF BRIGHT HIGHLIGHTS FLICKER.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_FSR_PRE_EXPOSURE" => [
            "OVERRIDES THE PRE-EXPOSURE SCALAR PASSED TO PC FSR.",
            "GAME DEFAULT USES THE ENGINE'S VALUE. APPLIES LIVE.",
            "",
        ],
        "VICTORY_SKIP_BINK" => [
            "SKIPS STARTUP BINK INTRO VIDEOS FOR FASTER BOOT.",
            "APPLIES AT THE NEXT START.",
            "",
        ],
        "VICTORY_SKIP_TO_IIS" => [
            "JUMPS STRAIGHT TO THE INITIAL INTERACTIVE TITLE SCREEN.",
            "APPLIES AT THE NEXT START.",
            "",
        ],
        "VICTORY_HW_RT_BLAS_MB" => [
            "CAPS DEVICE-LOCAL VRAM USED BY HARDWARE RAY TRACING BLAS",
            "GEOMETRY BEFORE SPILLING OLDER STRUCTURES.",
            "AUTO SCALES BY GPU VRAM TIER. NEXT START.",
        ],
        "VICTORY_VRAM_BUDGET_MB" => [
            "OVERRIDES THE DXGI VIDEO MEMORY BUDGET USED FOR TEXTURE",
            "AND POOL EVICTION DECISIONS.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_TEXTURE_SOFT_MB" => [
            "SOFT TARGET IN MB FOR RESIDENT GPU TEXTURE POOLS.",
            "LOWER TRIMS IDLE TEXTURES SOONER IN DENSE CITY AREAS.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_HOST_RAM_FLOOR_MB" => [
            "MINIMUM FREE PHYSICAL RAM KEPT BEFORE EXPANDING SHADOW",
            "AND MIRROR ALLOCATIONS (PREVENTS PAGEFILE THRASHING).",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_REAPER_MB" => [
            "PER-FRAME DEFERRED D3D12 RESOURCE REAPER BUDGET.",
            "512 MB/FRAME DRAINS STREAMING CHURN WITHOUT STALLING.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_LOW_MEMORY" => [
            "CONTROLS WORKING-SET AND UNTOUCHED HEAP TRIMMING.",
            "AGGRESSIVE HELPS 16-32 GB PCS; KEEP ALL AVOIDS RE-FAULTS.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_KEEP_GRAPHICS_PIPELINES" => [
            "ON: NEVER EVICTS COMPILED D3D12 GRAPHICS PIPELINE STATES",
            "DURING LONG DRIVES ACROSS THE MAP.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_LIBRARY_KEEP_MB" => [
            "MAXIMUM DISK/RAM SIZE FOR CACHED HOST PIPELINE LIBRARIES.",
            "APPLIES AT THE NEXT START.",
            "",
        ],
        "VICTORY_DSTORAGE_WORKERS" => [
            "DECOMPRESSION WORKER THREAD COUNT FOR ZLIB AND BCPACK",
            "ASSET STREAMING WHEN DRIVING FAST.",
            "AUTO SCALES TO CPU CORES. NEXT START.",
        ],
        "VICTORY_AUDIO_LOCK" => [
            "VIRTUALLOCKS THE APU AUDIO HEAP IN PHYSICAL RAM SO OS",
            "PAGING NEVER CAUSES AUDIO CRACKLE UNDER HEAVY STREAMING.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_AUDIO_MIX_GUARD" => [
            "RELEASES STUCK NO-OUTPUT AUDIO STREAM LOCKS SO MIXING",
            "NEVER STALLS EARLY BOOT OR CUTSCENES.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_TRAINER" => [
            "EXPOSES THE SHARED CONTROLLER PAGE AT 0X5A524F580000 FOR",
            "COMPATIBLE EXTERNAL TRAINER TOOLS.",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_MODS" => [
            "LOADS .DLL AND .ASI MODS FROM MODS\\ BESIDE VICTORY.EXE",
            "AND %LOCALAPPDATA%\\VICTORY\\MODS AT STARTUP.",
            "TURN OFF TO DIAGNOSE UNMODDED RUNS.",
        ],
        "VICTORY_ANTILAG2" => [
            "AMD RADEON ANTI-LAG 2 LOW-LATENCY SDK PACING ON AMD GPUS",
            "(YIELDS AUTOMATICALLY WHILE FRAME GENERATION RUNS).",
            "APPLIES LIVE ON THE NEXT FRAME.",
        ],
        "VICTORY_FG_LESS_CPU" => [
            "ALLOWS THE FSR FRAME GENERATION PRESENTER TO SLEEP",
            "BETWEEN FRAMES INSTEAD OF SPINNING HALF A CPU CORE.",
            "ON BY DEFAULT; APPLIES AT THE NEXT START.",
        ],
        "VICTORY_FSR_VERSION" => [
            "SELECTS THE FIDELITYFX UPSCALER PROVIDER VERSION",
            "(FORCE FSR 3.1.X OR 4.X IF A DRIVER VERSION MISBEHAVES).",
            "APPLIES AT THE NEXT START.",
        ],
        "VICTORY_EVEN_PACING" => [
            "BEGINS EVERY FRAME AT LEAST ONE INTERVAL AFTER THE LAST",
            "SO LATE FRAMES NEVER BURST TWO PRESENTS TOGETHER.",
            "APPLIES LIVE ON THE NEXT FRAME.",
        ],
        "VICTORY_RECHECK_LONG" => [
            "CHECKS STREAMED HEAP TEXTURES TWICE MORE AT +1,200 AND",
            "+3,600 FRAMES TO CATCH ROADS & CARS STREAMED LATE.",
            "ON BY DEFAULT; APPLIES AT THE NEXT START.",
        ],
        "VICTORY_COMPILER_GUARD" => [
            "CATCHES IN-PROCESS DRIVER SHADER COMPILER CRASHES ON",
            "PIPELINE WORKERS, QUARANTINES THE KEY, AND RECOVERS.",
            "ON BY DEFAULT; APPLIES AT THE NEXT START.",
        ],
        "VICTORY_DEFER_DISCARDS" => [
            "MOVES PIXEL SHADER DISCARDS INTO ONE EXIT BLOCK TO",
            "AVOID AN AMD RDNA 2 COMPILER MISCOMPILE (OPT-IN).",
            "RETRANSLATES AFFECTED SHADERS AT THE NEXT START.",
        ],
        v if v.starts_with("VICTORY_GAME_") => [
            "LIVE ENGINE GRAPHICS SETTING INJECTED INTO THE GAME'S",
            "OWN SETTINGSMANAGER BLOCK (GAME DEFAULT LEAVES IT UNCHANGED).",
            "APPLIES IMMEDIATELY ON THE NEXT FRAME AND SAVES.",
        ],
        _ => [""; 3],
    }
}

const ABOUT_SAVE_RESTART: [&str; 3] = [
    "SAVES THESE SETTINGS AND STARTS THE GAME AGAIN WITH THEM.",
    "PROGRESS SINCE YOUR LAST GAME SAVE IS LOST.",
    "",
];
const ABOUT_SAVE_NEXT: [&str; 3] = [
    "SAVES THESE SETTINGS FOR THE NEXT START. EACH CHANGE IS",
    "SAVED AS YOU MAKE IT TOO: THIS ONLY MAKES SURE.",
    "",
];
const ABOUT_RESET: [&str; 3] = [
    "DELETES YOUR SAVED SETTINGS: THE LAUNCHER DEFAULTS COME",
    "BACK AT THE NEXT START. YOUR GAME SAVES ARE KEPT.",
    "",
];
const ABOUT_CLOSE: [&str; 3] = [
    "CLOSES THIS MENU. CHANGES ARE SAVED AS YOU MAKE THEM.",
    "",
    "",
];

const ABOUT_SAVE_QUIT: [&str; 3] = [
    "SAVES THESE SETTINGS AND CLOSES THE GAME.",
    "PROGRESS SINCE YOUR LAST GAME SAVE IS LOST.",
    "",
];

const ACTIONS: [&str; 12] = [
    "PRELOAD SHADERS (RESTARTS THE GAME)",
    "CLEAR SHADER CACHE (RESTARTS THE GAME)",
    "RESET ALL TO PLAY DEFAULTS",
    "EXPORT SAVE (TO SAVES IN THE GAME FOLDER)",
    "IMPORT SAVE (PICK FROM SAVES)",
    "ZIP LOGS FOR A BUG REPORT",
    "CLOSE",
    "SAVE AND CLOSE GAME",
    "SAVE AND RESTART NOW",
    "SAVE FOR NEXT START",
    "EXPORT SETTINGS AND BINDINGS",
    "IMPORT SETTINGS AND BINDINGS",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuTab {
    All,
    Display,
    Controls,
    Visuals,
    Engine,
    Actions,
}

impl MenuTab {
    const ALL: [MenuTab; 6] = [
        MenuTab::All,
        MenuTab::Display,
        MenuTab::Controls,
        MenuTab::Visuals,
        MenuTab::Engine,
        MenuTab::Actions,
    ];

    const fn label(self) -> &'static str {
        match self {
            MenuTab::All => "ALL",
            MenuTab::Display => "DISPLAY",
            MenuTab::Controls => "CONTROLS",
            MenuTab::Visuals => "VISUALS",
            MenuTab::Engine => "ENGINE",
            MenuTab::Actions => "ACTIONS",
        }
    }

    fn step(self, dir: isize) -> MenuTab {
        let idx = Self::ALL.iter().position(|&t| t == self).unwrap_or(0) as isize;
        let next = (idx + dir).rem_euclid(Self::ALL.len() as isize) as usize;
        Self::ALL[next]
    }

    fn matches_row(self, row: usize) -> bool {
        match self {
            MenuTab::All => true,
            MenuTab::Actions => row >= ITEMS.len(),
            other => ITEMS.get(row).is_some_and(|i| item_tab(i.var) == other),
        }
    }
}

fn item_tab(var: &str) -> MenuTab {
    match var {
        "VICTORY_ADVISOR"
        | DLSS
        | FSR
        | DITTO_UPSCALE
        | FRAMEGEN
        | FG_TYPE
        | "VICTORY_MOVIE_GATE"
        | "VICTORY_FRAMEGEN_HUDLESS"
        | "VICTORY_FG_PACE_MADE"
        | "VICTORY_FG_LIMIT_FPS"
        | MFG
        | FORCE_MFG
        | "VICTORY_MENU_FPS"
        | "VICTORY_GAME_SYNC_INTERVAL"
        | REFLEX
        | "VICTORY_REFLEX_SLEEP"
        | "VICTORY_ANTILAG2"
        | "VICTORY_FG_LESS_CPU"
        | "VICTORY_FSR_VERSION"
        | "VICTORY_EVEN_PACING"
        | "VICTORY_FPS_LINE"
        | HUD_SIDE
        | "VICTORY_PANEL"
        | "VICTORY_UI_PCT"
        | "VICTORY_MENU_OPACITY"
        | "VICTORY_FULLSCREEN"
        | "VICTORY_FULLSCREEN_BARS"
        | "VICTORY_TEARING"
        | "VICTORY_DARK_TITLE"
        | "VICTORY_KEEP_AWAKE"
        | "VICTORY_HDR"
        | "VICTORY_HDR_MAX_NITS"
        | "VICTORY_HDR_PAPER_WHITE"
        | "VICTORY_HUD_PLACEMENT"
        | "VICTORY_HUD_SCALE"
        | ADAPTER
        | CONSOLE
        | X_RES
        | S_RES
        | S_OUT
        | DLSS_PRESET
        | SHARPEN
        | SHARPENER => MenuTab::Display,
        "VICTORY_CONTROLS"
        | "VICTORY_PROMPTS"
        | "VICTORY_MOUSE_CAPTURE"
        | "VICTORY_MNK"
        | "VICTORY_NATIVE_MOUSE"
        | BINDS
        | "VICTORY_KEYBOARD_DRIVING"
        | "VICTORY_VEHICLE_AUTO_CENTER"
        | "VICTORY_LMB_MELEE"
        | FIRST_PERSON
        | "VICTORY_MOUSE_SENS"
        | "VICTORY_ADS_SENS"
        | "VICTORY_MOUSE_INVERT_Y"
        | "VICTORY_WALK_SCALE"
        | "VICTORY_MENU_MOUSE"
        | "VICTORY_WHEEL_SENS"
        | "VICTORY_WHEEL_SCROLL_INVERT"
        | "VICTORY_MAP_DRAG_SENS"
        | "VICTORY_MAP_DRAG_INVERT"
        | "VICTORY_KEY_STICK_MENU"
        | "VICTORY_IME_ENGLISH"
        | "VICTORY_DUALSENSE"
        | "VICTORY_DS_TRIGGERS"
        | "VICTORY_DS_LIGHTBAR"
        | "VICTORY_GENERIC_PADS"
        | "VICTORY_MENU_PAD" => MenuTab::Controls,
        PERF_PRESET
        | "VICTORY_TEXTURE_DROP"
        | "VICTORY_TEXTURE_MAX"
        | "VICTORY_KEEP_GAME_TAA"
        | "VICTORY_FSR_AUTO_EXPOSURE"
        | "VICTORY_FSR_PRE_EXPOSURE"
        | "VICTORY_AMBIENT"
        | "VICTORY_SHADOW_LIFT"
        | "VICTORY_EXPOSURE"
        | "VICTORY_PROBE_NEUTRAL"
        | "VICTORY_AMBIENT_SPECULAR"
        | "VICTORY_AMBIENT_AIR"
        | RT
        | "VICTORY_WATER_LIGHT"
        | "VICTORY_NO_VIGNETTE"
        | "VICTORY_NO_AIM_VIGNETTE"
        | "VICTORY_NO_SCREEN_GRADIENT"
        | "VICTORY_NO_SCREEN_OVERLAY"
        | "VICTORY_NO_LENS_FLARE"
        | "VICTORY_NO_DOF"
        | "VICTORY_SKIP_BINK"
        | "VICTORY_SKIP_TO_IIS" => MenuTab::Visuals,
        "VICTORY_GAME_RT_SUN_SHADOWS"
        | "VICTORY_GAME_RT_LOCAL_SHADOWS"
        | "VICTORY_GAME_RT_MOVING_SHADOWS"
        | "VICTORY_GAME_BVH_QUALITY"
        | "VICTORY_GAME_ASYNC_COMPUTE"
        | "VICTORY_GAME_VRS" => MenuTab::Engine,
        v if v.starts_with("VICTORY_GAME_") => MenuTab::Visuals,
        _ => MenuTab::Engine,
    }
}

fn tier_badge(caps: crate::streamline::GpuCaps) -> (&'static str, Rgb, Rgb) {
    use crate::streamline::GpuTier;
    if caps.unrestricted {
        return ("UNLOCKED", theme::AMBER, theme::BADGE_AMBER_BG);
    }
    match caps.tier {
        GpuTier::NvidiaRtx50 => ("RTX 50", theme::MINT, theme::BADGE_LIVE_BG),
        GpuTier::NvidiaRtx40 => ("RTX 40", theme::CYAN, theme::BADGE_CYAN_BG),
        GpuTier::NvidiaRtx20_30 => ("RTX 20/30", theme::CYAN, theme::BADGE_CYAN_BG),
        GpuTier::NvidiaGtx => ("GTX", theme::LABEL, theme::WELL),
        GpuTier::AmdRx9000 => ("RX 9000", theme::PINK, theme::BADGE_PINK_BG),
        GpuTier::AmdRx5000_7000 => ("RX 5-7K", theme::PINK, theme::BADGE_PINK_BG),
        GpuTier::AmdRdna35 => ("RDNA 3.5", theme::PINK, theme::BADGE_PINK_BG),
        GpuTier::AmdRx500 => ("RX 500", theme::LABEL, theme::WELL),
        GpuTier::Other => ("AUTO GPU", theme::LABEL, theme::WELL),
    }
}

fn action_badge(act_idx: usize) -> (&'static str, Rgb, Rgb) {
    match act_idx {
        SAVE_RESTART => ("RESTART", theme::PINK, theme::BADGE_PINK_BG),
        SAVE_QUIT => ("QUIT", theme::PINK, theme::BADGE_PINK_BG),
        SAVE_NEXT => ("SAVE", theme::CYAN, theme::BADGE_CYAN_BG),
        PRELOAD => ("BUILD", theme::CYAN, theme::BADGE_CYAN_BG),
        CLEAR => ("CLEAR", theme::AMBER, theme::BADGE_AMBER_BG),
        RESET => ("RESET", theme::AMBER, theme::BADGE_AMBER_BG),
        EXPORT | EXPORT_SETTINGS => ("EXPORT", theme::CYAN, theme::BADGE_CYAN_BG),
        IMPORT | IMPORT_SETTINGS => ("IMPORT", theme::CYAN, theme::BADGE_CYAN_BG),
        LOGS => ("ZIP", theme::CYAN, theme::BADGE_CYAN_BG),
        _ => ("CLOSE", theme::MUTED, theme::WELL),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Then {
    Play,
    Preload,
    ClearShaders,
}

impl Then {
    fn switch(self) -> &'static str {
        match self {
            Then::Play => "",
            Then::Preload => "$env:VICTORY_PRELOAD='1'; ",
            Then::ClearShaders => "$env:VICTORY_CLEAR_SHADERS='1'; ",
        }
    }
}

fn get(var: &str) -> String {
    std::env::var(var).unwrap_or_default()
}

fn settings_file() -> Option<std::path::PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(std::path::PathBuf::from);
    set("VICTORY_MENU_FILE")
        .or_else(|| set("VICTORY_HOME").map(|home| home.join("victory-settings.txt")))
        .or_else(|| set("LOCALAPPDATA").map(|base| base.join("victory").join("victory-settings.txt")))
}

/// Decodes raw file bytes into a `String`, handling UTF-16 LE (`FF FE`),
/// UTF-16 BE (`FE FF`), UTF-8 BOM (`EF BB BF`), and lossy UTF-8 fallback.
fn decode_text_bytes(bytes: &[u8]) -> String {
    let utf16 = |rest: &[u8], word: fn([u8; 2]) -> u16| -> String {
        let words = rest.chunks_exact(2).map(|c| word([c[0], c[1]]));
        char::decode_utf16(words).map(|c| c.unwrap_or('\u{FFFD}')).collect()
    };
    let decoded = match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    };
    decoded.trim_start_matches('\u{FEFF}').to_owned()
}

fn read_text_lossy(path: &std::path::Path) -> Option<String> {
    std::fs::read(path).ok().map(|b| decode_text_bytes(&b))
}

fn current_auto_center_choice() -> String {
    let raw = std::env::var("VICTORY_VEHICLE_MOUSE_AUTOCENTER")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("VICTORY_VEHICLE_AUTO_CENTER").ok())
        .unwrap_or_default();
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "true" => "1".to_owned(),
        "auto" | "delay" | "pc" => "auto".to_owned(),
        _ => String::new(),
    }
}

fn menu_bg_color(opacity: &str) -> Rgb {
    match opacity {
        "100" => (4, 3, 8),
        "85" => (22, 17, 36),
        "75" => (30, 23, 48),
        _ => theme::BG,
    }
}

pub(crate) fn warmup_seconds() -> Option<u64> {
    get("VICTORY_WARMUP_RESTART").parse().ok().filter(|s| *s > 0)
}

fn mark_written(mark: &std::path::Path) -> bool {
    if let Some(dir) = mark.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(mark, "this victory.exe was warmed up (its first start, then a restart)\r\n").is_ok()
}

pub(crate) fn warmup_notice(seconds: u64) -> Vec<String> {
    vec![
        "FIRST START OF THIS VERSION: A ONE-TIME WARM-UP".to_owned(),
        format!("THE GAME RESTARTS BY ITSELF {seconds} SECONDS AFTER IT"),
        "LOADS INTO THE GAME (PRESS A AT THE TITLE SCREEN)".to_owned(),
        "THIS HAPPENS ONCE PER NEW VERSION, AND IS NEEDED:".to_owned(),
        "WITHOUT IT THE FIRST RUN STAYS AT ABOUT 14 FPS".to_owned(),
        String::new(),
    ]
}

fn new_console(command_line: &str, cwd: Option<&std::ffi::OsStr>) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{CREATE_NEW_CONSOLE, CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW};
    let mut line: Vec<u16> = command_line.encode_utf16().chain(Some(0)).collect();
    let cwd = cwd.map(|p| p.encode_wide().chain(Some(0)).collect::<Vec<_>>());
    // SAFETY: plain structs, zero is their empty value.
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    // SAFETY: plain struct, zero is its empty value.
    let mut process: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `line` is a writable NUL-terminated UTF-16 string and `cwd` outlives the call.
    let made = unsafe {
        CreateProcessW(
            std::ptr::null(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_NEW_CONSOLE,
            std::ptr::null(),
            cwd.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
            &startup,
            &mut process,
        )
    };
    if made == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `CreateProcessW` succeeded and returned valid thread and process handles.
    unsafe {
        CloseHandle(process.hThread);
        CloseHandle(process.hProcess);
    }
    Ok(())
}

static BEFORE_RESTART: OnceLock<fn()> = OnceLock::new();

/// Registers a callback invoked right before the settings menu restarts the process
/// (after the presenter lock is released, to stop controller rumble and flush state).
pub fn set_before_restart(f: fn()) {
    let _ = BEFORE_RESTART.set(f);
}

fn ps_single_quote(s: &str) -> String {
    // PowerShell treats typographic single quotes (U+2018..=U+201B) as string
    // delimiters too (#563), so double every quote form inside single quotes.
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        out.push(ch);
        if matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn is_safe_ps_flag(token: &str) -> bool {
    let rest = token.strip_prefix("--").or_else(|| token.strip_prefix('-'));
    rest.is_some_and(|r| {
        !r.is_empty()
            && r.as_bytes()[0].is_ascii_alphabetic()
            && r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

/// Splits a PowerShell-style argument string (single-quoted tokens with `''` escapes,
/// or whitespace-delimited words) and re-emits each token safely: simple `-Flag` /
/// `--flag` tokens and the launcher's `$env:VICTORY_MENU_EXE` reference stay bare, and
/// every other token is single-quoted verbatim (no arbitrary `$`, `;`, `|`, or `` ` `` expansion).
fn sanitize_ps_args(args: &str) -> String {
    let mut out = Vec::new();
    let mut chars = args.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        let mut tok = String::new();
        let mut was_quoted = false;
        while let Some(&ch) = chars.peek() {
            if ch == '\'' {
                was_quoted = true;
                chars.next();
                while let Some(inner) = chars.next() {
                    if inner == '\'' {
                        if chars.peek() == Some(&'\'') {
                            chars.next();
                            tok.push('\'');
                        } else {
                            break;
                        }
                    } else if !inner.is_control() {
                        tok.push(inner);
                    }
                }
            } else if ch.is_whitespace() {
                break;
            } else {
                chars.next();
                if !ch.is_control() {
                    tok.push(ch);
                }
            }
        }
        if !tok.is_empty() || was_quoted {
            if !was_quoted && (is_safe_ps_flag(&tok) || tok == "$env:VICTORY_MENU_EXE") {
                out.push(tok);
            } else {
                out.push(ps_single_quote(&tok));
            }
        }
    }
    out.join(" ")
}

/// Encodes `script` as UTF-16LE Base64 for `powershell.exe -EncodedCommand`.
fn encode_powershell_command(script: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 0x3f) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 0x3f) as usize] as char } else { '=' });
    }
    out
}

fn build_restart_script(play: &str, args: &str, pid: u32, then: Then) -> String {
    let play = if play == "$env:VICTORY_MENU_PLAY" {
        play.to_owned()
    } else {
        ps_single_quote(play)
    };
    let args = sanitize_ps_args(args);
    let env = then.switch();
    let call = if args.is_empty() { format!("& {play}") } else { format!("& {play} {args}") };
    format!(
        "Wait-Process -Id {pid} -ErrorAction SilentlyContinue; {env}{call}; if ($LASTEXITCODE) {{ Read-Host 'The start failed (see above). Press Enter to close this window' }}"
    )
}

/// Builds a PowerShell script that invokes `<exe> nv-profile --mb <mb>` through
/// Windows UAC (`-Verb RunAs`), returning the child exit code or `1223`
/// (`ERROR_CANCELLED`) when the user dismisses the prompt.
fn build_nv_profile_uac_script(exe_path: &str, mb: u32) -> String {
    let quoted = ps_single_quote(exe_path);
    format!(
        "try {{ $p = Start-Process -FilePath {quoted} -ArgumentList @('nv-profile','--mb','{mb}') -Verb RunAs -WindowStyle Hidden -Wait -PassThru; exit $p.ExitCode }} catch [System.ComponentModel.Win32Exception] {{ if ($_.Exception.NativeErrorCode -eq 1223) {{ exit 1223 }}; exit 1 }} catch {{ exit 1 }}"
    )
}

/// Maps the exit code from [`build_nv_profile_uac_script`] to an updated F1
/// row label (on success) and status-bar note.
fn nv_heap_outcome(code: Option<i32>, mb: u32) -> (Option<String>, String) {
    match code {
        Some(0) => (
            Some(format!("{mb} MB (SET - RESTART TO APPLY)")),
            format!("SHADER HEAP SET TO {mb} MB. RESTART GAME TO APPLY"),
        ),
        Some(1223) => (None, "ADMIN PROMPT CANCELLED".to_owned()),
        _ => (None, format!("COULD NOT SET HEAP. RUN ADMIN: VICTORY NV-PROFILE --MB {mb}")),
    }
}

fn resolve_nv_profile_exe() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && exe.is_file()
    {
        return Some(exe);
    }
    std::env::var_os("VICTORY_MENU_PLAY")
        .map(PathBuf::from)
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")) && p.is_file())
}

/// Completes a restart requested by [`Menu::frame`] AFTER the presenter lock has been
/// released: launches the launcher (or this exe directly for `own_command`) in a new console
/// waiting on our PID (via PowerShell `-EncodedCommand`), stops Streamline, invokes the
/// `before_restart` hook, saves the pipeline cache, then exits.
pub(super) fn finish_restart(then: Then, own_command: bool) {
    let quoted = |s: &std::ffi::OsStr| ps_single_quote(&s.to_string_lossy());
    let (play, args) = match std::env::var_os("VICTORY_MENU_PLAY") {
        // By its variable, not its text: immune to typographic quotes and other special characters (#563).
        Some(_) => ("$env:VICTORY_MENU_PLAY".to_owned(), get("VICTORY_MENU_ARGS")),
        None => {
            let Some(exe) = std::env::current_exe().ok().filter(|_| own_command) else {
                return;
            };
            let args: Vec<String> = std::env::args_os().skip(1).map(|a| quoted(&a)).collect();
            (exe.to_string_lossy().into_owned(), args.join(" "))
        }
    };
    let cwd = std::env::var_os("VICTORY_MENU_CWD").filter(|p| !p.is_empty());
    let script = build_restart_script(&play, &args, std::process::id(), then);
    let encoded = encode_powershell_command(&script);
    let cmdline = format!("powershell.exe -NoProfile -ExecutionPolicy Bypass -EncodedCommand {encoded}");
    if let Err(e) = new_console(&cmdline, cwd.as_deref()) {
        tracing::warn!(error = %e, "settings menu: restart failed");
        return;
    }
    tracing::info!(?then, own_command, "settings menu: restarting");
    if let Err(error) = crate::streamline::shutdown() {
        tracing::warn!(%error, "restarting with Streamline resources still owned by this process");
    }
    if let Some(hook) = BEFORE_RESTART.get() {
        hook();
    }
    crate::pipeline::save_pipeline_cache();
    // Terminate directly so live title threads cannot deadlock on CRT/DllMain loader locks.
    // If the FG pacer failed to drain, Windows reclaims resources with the process.
    // SAFETY: this is the current process and the restart has been requested.
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        TerminateProcess(GetCurrentProcess(), 0);
    }
    std::process::exit(0);
}

fn live(item: &Item) -> bool {
    item.live
        || (item.var == "VICTORY_MENU_FRAMEGEN" && crate::streamline::framegen_live())
        || (item.var == REFLEX && crate::streamline::reflex_ready())
}

/// `VICTORY_HUD_SIDE=right` (F1, FPS AND STATS POSITION): the frame-rate line and the stats
/// panel in the top right corner. They sat top left only, over what the title shows there.
pub(super) fn hud_right() -> &'static AtomicBool {
    static ON: OnceLock<AtomicBool> = OnceLock::new();
    ON.get_or_init(|| AtomicBool::new(std::env::var_os(HUD_SIDE).is_some_and(|v| v == "right")))
}

/// The left edge of a box `w` wide in a picture `width` wide, `margin` from the side the
/// frame-rate line and the panel are on ([`hud_right`]); at the picture's edge where it
/// does not fit.
pub(super) fn hud_x(right: bool, w: u32, width: u32, margin: u32) -> u32 {
    let room = width.saturating_sub(w);
    if right { room.saturating_sub(margin) } else { margin.min(room) }
}

fn fps_line_on() -> &'static AtomicBool {
    static ON: OnceLock<AtomicBool> = OnceLock::new();
    ON.get_or_init(|| AtomicBool::new(std::env::var_os("VICTORY_FPS_LINE").is_none_or(|v| v != "0")))
}

fn fps_line() -> Option<String> {
    if !fps_line_on().load(Ordering::Relaxed) {
        return None;
    }
    if super::panel::shown().load(Ordering::Relaxed) {
        return None;
    }
    let fps = f64::from(super::METER_FPS_TENTHS.load(Ordering::Relaxed)) / 10.0;
    if fps <= 0.0 {
        return None;
    }
    Some(match crate::streamline::shown_per_frame() {
        1 => format!("FPS: {fps:.1}"),
        per => format!("FPS: {fps:.1}   FG: {:.1}", fps * f64::from(per)),
    })
}

fn index_of(item: &Item, value: &str) -> Option<usize> {
    if matches!(item.var, "VICTORY_SHADOW_LIFT" | SHARPEN) && value.is_empty() {
        return Some(0);
    }
    // Unset is OFF, the middle step.
    if item.var == "VICTORY_EXPOSURE" && value.is_empty() {
        return item.values().iter().position(|(v, _)| *v == "0");
    }
    item.values().iter().position(|(v, _)| *v == value)
}

/// The value `RESET ALL TO PLAY DEFAULTS` sets `item` to (normally its first choice,
/// except rows whose neutral default sits in the middle of the list).
fn default_value(item: &Item) -> &'static str {
    if item.var == "VICTORY_EXPOSURE" {
        "0"
    } else {
        item.values[0].0
    }
}

/// At larger Series S outputs the saved numbers select upscaling modes. Show the
/// size the launcher targets with DLSS. A missing SDK or the PC FSR path
/// can keep the smaller output at startup, so the preview is conditional.
fn large_series_s_resolution(
    scene: &str, picture: &str, dlss: &str, pc_fsr: bool, streamline_configured: bool,
) -> Option<String> {
    let output = match picture {
        "1440" => [2560, 1440],
        "4k" => [3840, 2160],
        _ => return None,
    };
    let (_, mut mode) = *S_MODES.iter().find(|(size, _)| *size == scene)?;
    if matches!(dlss, "" | "off") {
        if !pc_fsr {
            return Some("1280X720 (THE GAME)".to_owned());
        }
        mode = "quality";
    }
    let item = ITEMS.iter().find(|i| i.var == DLSS)?;
    let choice = shown_value(item, mode);
    if pc_fsr || !streamline_configured {
        return Some(choice);
    }
    let target = crate::streamline::Mode::from_name(mode)?.for_series_s_output(output);
    let [width, height] = target.render_size(output);
    Some(format!("{choice} ({width}X{height})"))
}

fn shown_value(item: &Item, value: &str) -> String {
    if item.var == NV_HEAP {
        return value.to_ascii_uppercase();
    }
    match index_of(item, value) {
        Some(i) => item.values()[i].1.to_owned(),
        None if value.is_empty() => "NOT SET".to_owned(),
        None => value.to_ascii_uppercase(),
    }
}

fn rt_choice_from_flags(hw_rt: &str, sw_bvh: &str) -> &'static str {
    if hw_rt == "1" {
        "hardware"
    } else if sw_bvh == "1" {
        "software"
    } else {
        "off"
    }
}

/// Formats the `RAY TRACING` value alongside `(NOW: ...)` when the editable
/// choice differs from the running mode (upstream `54d92e52`).
fn shown_rt_value(item: &Item, value: &str, running: crate::hwrt::Mode) -> String {
    let shown = shown_value(item, value);
    let active = running.label();
    if shown != active {
        format!("{shown} (NOW: {active})")
    } else {
        shown
    }
}

/// Keeps a list viewport (`scroll`) steady until `at` moves past its top or
/// bottom edge (clamped to `[0, total.saturating_sub(visible)]`).
fn keep_in_view(scroll: usize, at: usize, total: usize, visible: usize) -> usize {
    let max_scroll = total.saturating_sub(visible);
    let mut s = scroll.min(max_scroll);
    if at < s {
        s = at;
    } else if visible > 0 && at >= s + visible {
        s = at + 1 - visible;
    }
    s.min(max_scroll)
}

/// Applies wheel scroll notches to `(at, scroll)` without wrapping past list
/// ends; the viewport moves with the wheel and only pulls `at` when needed.
fn scroll_wheel(at: usize, scroll: usize, total: usize, visible: usize, dir: isize) -> (usize, usize) {
    if total == 0 {
        return (0, 0);
    }
    let max_at = total - 1;
    let max_scroll = total.saturating_sub(visible);
    let next_at = (at as isize + dir).clamp(0, max_at as isize) as usize;
    let next_scroll = (scroll as isize + dir).clamp(0, max_scroll as isize) as usize;
    (next_at, keep_in_view(next_scroll, next_at, total, visible))
}

#[derive(Clone, Copy)]
enum MenuKey {
    Keyboard(u16),
    Pad(u16),
}

static MENU_KEYS: Mutex<Vec<MenuKey>> = Mutex::new(Vec::new());
static PAD_TOGGLES: AtomicUsize = AtomicUsize::new(0);
static PAD_GENERATION: AtomicUsize = AtomicUsize::new(0);

pub fn settings_pad_capture() -> (bool, bool) {
    let pending = PAD_TOGGLES.load(Ordering::Acquire) != 0;
    (crate::SETTINGS_MENU_OPEN.load(Ordering::Relaxed), pending)
}

pub fn settings_pad_key(key: Option<u16>) {
    let mut keys = MENU_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    match key {
        Some(vk) => {
            if vk == VK_F1 {
                PAD_TOGGLES.fetch_add(1, Ordering::Relaxed);
            }
            keys.push(MenuKey::Pad(vk));
        }
        None => {
            PAD_GENERATION.fetch_add(1, Ordering::Release);
            keys.retain(|key| {
                if matches!(key, MenuKey::Pad(VK_F1)) {
                    PAD_TOGGLES.fetch_sub(1, Ordering::Release);
                }
                matches!(key, MenuKey::Keyboard(_))
            });
        }
    }
}

fn focused() -> bool {
    let mut process = 0;
    // SAFETY: plain foreground window query writing a local u32.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

fn watch_keys() {
    static WATCH: std::sync::Once = std::sync::Once::new();
    WATCH.call_once(|| {
        let _ = std::thread::Builder::new().name("settings menu keys".into()).spawn(|| {
            const WATCHED: [u16; 8] = [VK_F1, VK_UP, VK_DOWN, VK_LEFT, VK_RIGHT, VK_RETURN, VK_ESCAPE, VK_TAB];
            const REPEAT_DELAY: u32 = 30;
            const REPEAT_EVERY: u32 = 6;
            let mut held = [0u32; WATCHED.len()];
            loop {
                std::thread::sleep(Duration::from_millis(10));
                let ours = focused();
                for (i, &vk) in WATCHED.iter().enumerate() {
                    // SAFETY: plain virtual-key query.
                    let down = ours && unsafe { GetAsyncKeyState(i32::from(vk)) } < 0;
                    if down {
                        let repeatable = matches!(vk, VK_UP | VK_DOWN | VK_LEFT | VK_RIGHT);
                        let fire = held[i] == 0
                            || (repeatable
                                && held[i] >= REPEAT_DELAY
                                && (held[i] - REPEAT_DELAY).is_multiple_of(REPEAT_EVERY));
                        if fire {
                            MENU_KEYS.lock().unwrap_or_else(|e| e.into_inner()).push(MenuKey::Keyboard(vk));
                        }
                        held[i] = held[i].saturating_add(1);
                    } else {
                        held[i] = 0;
                    }
                }
            }
        });
    });
}

fn scale_pct(height: u32) -> u32 {
    std::env::var("VICTORY_UI_PCT").ok().and_then(|v| v.parse::<u32>().ok()).filter(|&s| s >= 50).unwrap_or_else(|| ((height * 117) / 1080).clamp(95, 275))
}

#[inline]
fn s(base: u32, pct: u32) -> u32 {
    ((base * pct) + 50) / 100
}

fn menu_size(pct: u32) -> (u32, u32) {
    (s(720, pct).max(516), s(640, pct).max(450))
}

fn pill_size_for(line: &str, pct: u32) -> (u32, u32) {
    let has_fg = line.contains("FG:");
    let w = if has_fg { s(222, pct).max(166) } else { s(112, pct).max(88) };
    (w, s(31, pct).max(24))
}

#[inline]
fn bar_height(pct: u32) -> u32 {
    s(3, pct).max(2)
}

#[inline]
fn header_bottom(pct: u32) -> u32 {
    bar_height(pct) + s(52, pct)
}

#[inline]
fn tab_strip_bottom(pct: u32) -> u32 {
    header_bottom(pct) + s(30, pct)
}

#[inline]
fn list_row_height(pct: u32) -> u32 {
    s(22, pct).max(1)
}

#[inline]
fn list_first_y(pct: u32) -> u32 {
    tab_strip_bottom(pct) + s(5, pct)
}

#[inline]
fn row_bounds_x(panel_w: u32, pct: u32) -> (u32, u32) {
    (s(12, pct), panel_w.saturating_sub(s(18, pct)))
}

#[inline]
fn value_pill_x(panel_w: u32, pct: u32) -> (u32, u32) {
    let (_, row_r) = row_bounds_x(panel_w, pct);
    let x0 = s(362, pct);
    let x1 = row_r.saturating_sub(s(66, pct)).max(x0 + s(90, pct));
    (x0, x1)
}

#[inline]
fn close_button_rect(panel_w: u32, pct: u32) -> (u32, u32, u32, u32) {
    let pad = s(16, pct);
    let w = s(22, pct);
    let h = s(19, pct);
    let x1 = panel_w.saturating_sub(pad);
    let x0 = x1.saturating_sub(w);
    let y0 = bar_height(pct) + s(9, pct);
    (x0, y0, x1, y0 + h)
}

fn tab_pill_rect(panel_w: u32, pct: u32, index: usize) -> (u32, u32, u32, u32) {
    let pad = s(14, pct);
    let gap = s(6, pct);
    let count = MenuTab::ALL.len() as u32;
    let avail = panel_w.saturating_sub(pad * 2 + gap * (count - 1));
    let tab_w = (avail / count).max(1);
    let x0 = pad + (index as u32) * (tab_w + gap);
    let x1 = if index + 1 == MenuTab::ALL.len() {
        panel_w.saturating_sub(pad)
    } else {
        x0 + tab_w
    };
    let y0 = header_bottom(pct) + s(4, pct);
    let y1 = tab_strip_bottom(pct).saturating_sub(s(4, pct));
    (x0, y0, x1, y1)
}

#[allow(clippy::too_many_arguments, reason = "canvas geometry and viewport scroll state")]
fn render_scrollbar(
    c: &mut Canvas,
    panel_w: u32,
    pct: u32,
    top_y: u32,
    list_h: u32,
    first: usize,
    visible: usize,
    total: usize,
) {
    if total <= visible || visible == 0 || list_h < 8 {
        return;
    }
    let tx0 = panel_w.saturating_sub(s(11, pct));
    let tx1 = panel_w.saturating_sub(s(6, pct)).max(tx0 + 2);
    let bot_y = top_y + list_h;
    c.fill_rect(tx0, top_y, tx1, bot_y, theme::SCROLL_TRACK);
    let thumb_h = ((list_h as u64 * visible as u64) / total as u64).max(u64::from(s(22, pct))) as u32;
    let thumb_h = thumb_h.min(list_h);
    let max_scroll = (total - visible).max(1) as u64;
    let travel = list_h.saturating_sub(thumb_h) as u64;
    let thumb_y = top_y + ((travel * (first as u64).min(max_scroll)) / max_scroll) as u32;
    let thumb_bot = (thumb_y + thumb_h).min(bot_y);
    c.fill_rect(tx0, thumb_y, tx1, thumb_bot, theme::SCROLL_THUMB);
    let cap = s(2, pct).max(1);
    c.fill_rect(tx0, thumb_y, tx1, (thumb_y + cap).min(thumb_bot), theme::CYAN);
}

struct Buffers {
    format: DXGI_FORMAT,
    pct: u32,
    width: u32,
    height: u32,
    pitch: u32,
    uploads: Vec<(ID3D12Resource, *mut u8)>,
    card: ID3D12Resource,
    turn: usize,
    fresh: bool,
    used: bool,
}

// SAFETY: D3D12 resources are free-threaded and upload pointers are only written under the presenter lock.
unsafe impl Send for Buffers {}

impl Buffers {
    fn new(host: &Host, format: DXGI_FORMAT, pct: u32) -> Option<Buffers> {
        let (width, height) = menu_size(pct);
        let pitch = (width * bpp(format)?).next_multiple_of(256);
        let bytes = u64::from(pitch) * u64::from(height);
        let uploads = (0..UPLOADS).map(|_| host.upload_buffer(bytes)).collect::<Option<Vec<_>>>()?;
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut card: Option<ID3D12Resource> = None;
        // SAFETY: valid D3D12 device, heap properties, and buffer descriptor.
        unsafe {
            host.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut card)
                .ok()?;
        }
        Some(Buffers { format, pct, width, height, pitch, uploads, card: card?, turn: 0, fresh: false, used: false })
    }

    fn upload(&mut self, picture: Vec<u8>) {
        self.turn = (self.turn + 1) % UPLOADS;
        // SAFETY: the ring holds mapped upload buffers of at least `picture.len()` bytes not read for several frames.
        unsafe { std::ptr::copy_nonoverlapping(picture.as_ptr(), self.uploads[self.turn].1, picture.len()) };
        self.fresh = true;
    }
}

/// Last rendered F1 panel bounds in back-buffer pixels, used to hit-test mouse
/// hover and click events pushed from the window procedure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MenuLayout {
    frame_w: u32,
    frame_h: u32,
    dst_x: u32,
    dst_y: u32,
    panel_w: u32,
    panel_h: u32,
    pct: u32,
}

/// Converts a client-space pointer event to panel-local back-buffer pixels.
fn pointer_local(layout: MenuLayout, ev: crate::MenuPointerEvent) -> Option<(i64, i64)> {
    if ev.client_w == 0 || ev.client_h == 0 || layout.frame_w == 0 || layout.frame_h == 0 {
        return None;
    }
    let bx = (i64::from(ev.x) * i64::from(layout.frame_w)) / i64::from(ev.client_w);
    let by = (i64::from(ev.y) * i64::from(layout.frame_h)) / i64::from(ev.client_h);
    let lx = bx - i64::from(layout.dst_x);
    let ly = by - i64::from(layout.dst_y);
    (lx >= 0 && lx < i64::from(layout.panel_w) && ly >= 0 && ly < i64::from(layout.panel_h)).then_some((lx, ly))
}

fn hit_test_close(layout: MenuLayout, ev: crate::MenuPointerEvent) -> bool {
    let Some((lx, ly)) = pointer_local(layout, ev) else { return false };
    let (x0, y0, x1, y1) = close_button_rect(layout.panel_w, layout.pct);
    lx >= i64::from(x0) && lx < i64::from(x1) && ly >= i64::from(y0) && ly < i64::from(y1)
}

fn hit_test_tab(layout: MenuLayout, ev: crate::MenuPointerEvent) -> Option<MenuTab> {
    let (lx, ly) = pointer_local(layout, ev)?;
    for (idx, &tab) in MenuTab::ALL.iter().enumerate() {
        let (x0, y0, x1, y1) = tab_pill_rect(layout.panel_w, layout.pct, idx);
        if lx >= i64::from(x0) && lx < i64::from(x1) && ly >= i64::from(y0) && ly < i64::from(y1) {
            return Some(tab);
        }
    }
    None
}

/// Returns `Some(-1)` when pointing at the left `<` stepper inside the value
/// pill, `Some(1)` for the right `>` stepper, or `None` elsewhere.
fn hit_test_stepper(layout: MenuLayout, ev: crate::MenuPointerEvent) -> Option<isize> {
    let (lx, _) = pointer_local(layout, ev)?;
    let (x0, x1) = value_pill_x(layout.panel_w, layout.pct);
    let zone = i64::from(s(28, layout.pct));
    if lx >= i64::from(x0) && lx < i64::from(x0) + zone {
        Some(-1)
    } else if lx >= i64::from(x1) - zone && lx < i64::from(x1) {
        Some(1)
    } else {
        None
    }
}

/// Maps a client-space pointer event onto the visible row slot `0..visible_rows`
/// (`row_offset` skips non-selectable header notices such as `PICK_NONE`).
fn hit_test_row(
    layout: MenuLayout,
    ev: crate::MenuPointerEvent,
    row_offset: usize,
    visible_rows: usize,
) -> Option<usize> {
    if visible_rows == 0 {
        return None;
    }
    let (lx, ly) = pointer_local(layout, ev)?;
    let (row_l, row_r) = row_bounds_x(layout.panel_w, layout.pct);
    if lx < i64::from(row_l) || lx >= i64::from(row_r) {
        return None;
    }
    let row_h = i64::from(list_row_height(layout.pct));
    let first_y = i64::from(list_first_y(layout.pct)) + (row_offset as i64) * row_h;
    if ly < first_y {
        return None;
    }
    let slot = ((ly - first_y) / row_h) as usize;
    (slot < visible_rows).then_some(slot)
}

pub(super) struct Menu {
    values: Vec<String>,
    started: Vec<String>,
    caps: crate::streamline::GpuCaps,
    tab: MenuTab,
    hover_tab: Option<MenuTab>,
    hover_close: bool,
    at: usize,
    scroll: usize,
    note: String,
    changed: bool,
    painted: Option<String>,
    buffers: Option<Buffers>,
    failed: bool,
    imports: Vec<String>,
    import_at: usize,
    import_scroll: usize,
    picking: bool,
    /// Pending restart requested by the menu, warm-up, or save import
    /// (`Some((then, own_command))`), executed by `finish_restart` once
    /// `Host::present_planes` releases its presenter lock.
    pending_restart: Option<(Then, bool)>,
    binds: Option<binds::Binds>,
    binds_scroll: usize,
    last_layout: Option<MenuLayout>,
}

impl Menu {
    pub(super) fn new() -> Menu {
        watch_keys();
        if std::env::var_os("VICTORY_MENU_OPEN").is_some_and(|v| v == "1") {
            crate::SETTINGS_MENU_OPEN.store(true, Ordering::Relaxed);
        }
        Self::from_env_with_caps(crate::streamline::GpuCaps::detect())
    }

    fn from_env_with_caps(caps: crate::streamline::GpuCaps) -> Menu {
        let values: Vec<String> = ITEMS
            .iter()
            .map(|i| {
                let v = get(i.var);
                if i.var == RT {
                    rt_choice_from_flags(&get("VICTORY_HW_RT"), &get("VICTORY_BVH_BUILDER")).to_owned()
                } else if i.var == REFLEX {
                    match crate::streamline::ReflexMode::from_env_value(&v) {
                        crate::streamline::ReflexMode::Off => String::new(),
                        crate::streamline::ReflexMode::On => "on".to_owned(),
                        crate::streamline::ReflexMode::Boost => "boost".to_owned(),
                    }
                } else if i.var == "VICTORY_VEHICLE_AUTO_CENTER" {
                    current_auto_center_choice()
                } else if i.var == FIRST_PERSON {
                    if crate::firstperson::on() || v == "1" { "1" } else { "" }.to_owned()
                } else if matches!(i.var, CVV | DITTO_UPSCALE) && v != "1" {
                    String::new()
                } else {
                    v
                }
            })
            .collect();
        let mut menu = Menu {
            started: values.clone(),
            values,
            caps,
            tab: MenuTab::All,
            hover_tab: None,
            hover_close: false,
            at: 0,
            scroll: 0,
            note: String::new(),
            changed: true,
            painted: None,
            buffers: None,
            failed: false,
            imports: Vec::new(),
            import_at: 0,
            import_scroll: 0,
            picking: false,
            pending_restart: None,
            binds: None,
            binds_scroll: 0,
            last_layout: None,
        };
        menu.clamp_for_caps();
        menu.started = menu.values.clone();
        menu
    }

    fn open() -> bool {
        crate::SETTINGS_MENU_OPEN.load(Ordering::Relaxed)
    }

    fn value(&self, var: &str) -> &str {
        ITEMS.iter().position(|i| i.var == var).map_or("", |i| self.values[i].as_str())
    }

    fn item_idx(var: &str) -> Option<usize> {
        ITEMS.iter().position(|i| i.var == var)
    }

    fn disabled_reason(&self, row: usize) -> Option<&'static str> {
        if self.caps.unrestricted {
            return None;
        }
        let item = ITEMS.get(row)?;
        let mfg_on = self.value(MFG) == "1";
        match item.var {
            DLSS | DLSS_PRESET if !self.caps.dlss => Some("UNAVAILABLE: NEEDS AN NVIDIA RTX GPU (USE FSR BELOW)"),
            FSR if !self.caps.fsr_upscale => Some("UNAVAILABLE ON NVIDIA RTX: USES DLSS ABOVE"),
            FRAMEGEN
                if self
                    .caps
                    .max_framegen_x(self.value(FG_TYPE), mfg_on, self.value(FORCE_MFG) == "1")
                    == 0 =>
            {
                Some("PICK MVFG (ANY GPU) OR DITTOSR IN FRAME GEN TYPE BELOW")
            }
            FG_TYPE if self.caps.allowed_fg_types(mfg_on).len() <= 1 => {
                Some(match self.caps.allowed_fg_types(mfg_on).first().copied() {
                    Some("dlss") => "LOCKED TO DLSS ON THIS NVIDIA GPU",
                    Some("fsr") => "LOCKED TO FSR 3 ON THIS AMD GPU (FSR 4 NEEDS RX 9000)",
                    Some("fsr4") => "LOCKED TO FSR 4 ON THIS AMD GPU",
                    _ => "UNAVAILABLE: ONLY AUTO IS SUPPORTED ON THIS GPU",
                })
            }
            MFG if self.caps.tier == crate::streamline::GpuTier::NvidiaRtx50 => {
                Some("UNAVAILABLE: RTX 50 HAS NATIVE 6X DLSS MULTI-FRAME GEN")
            }
            MFG if self.caps.tier == crate::streamline::GpuTier::NvidiaRtx20_30 => {
                Some("UNAVAILABLE: RTX 20 / 30 USES MVFG OR FSR 3 FOR FRAME GEN")
            }
            MFG if !self.caps.is_rtx_40() => {
                Some("UNAVAILABLE: BUILT-IN 6X MFG UNLOCKER IS FOR RTX 40 CARDS")
            }
            FORCE_MFG if self.caps.tier == crate::streamline::GpuTier::NvidiaRtx40 => {
                Some("UNAVAILABLE: USE MFG UNLOCKER (RTX 40 6X) ABOVE INSTEAD")
            }
            FORCE_MFG if !self.caps.is_rtx_40() => Some("UNAVAILABLE: FORCE 3X IS FOR RTX 40 ONLY"),
            _ => None,
        }
    }

    fn value_allowed(&self, var: &str, val: &str) -> bool {
        let mfg_on = self.value(MFG) == "1";
        let force_rtx40_3x = self.value(FORCE_MFG) == "1";
        let fg_type = self.value(FG_TYPE);
        match var {
            DLSS => (self.caps.dlss || val == "off") && !(val == "dlaa" && self.value(CONSOLE) == "series-s"),
            FSR => (self.caps.fsr_upscale || val == "off") && !(val == "native" && self.value(CONSOLE) == "series-s"),
            FG_TYPE => self.caps.allows_fg_type(val, mfg_on),
            FRAMEGEN => {
                if val == "0" {
                    return true;
                }
                let max_x = self.caps.max_framegen_x(fg_type, mfg_on, force_rtx40_3x);
                val.parse::<u32>().is_ok_and(|x| x <= max_x)
            }
            _ => true,
        }
    }

    fn clamp_for_caps(&mut self) {
        if self.caps.unrestricted {
            return;
        }
        if !self.caps.dlss
            && let Some(idx) = Self::item_idx(DLSS)
        {
            "off".clone_into(&mut self.values[idx]);
        }
        if !self.caps.fsr_upscale
            && let Some(idx) = Self::item_idx(FSR)
        {
            "off".clone_into(&mut self.values[idx]);
        }
        if !self.caps.is_rtx_40()
            && let Some(idx) = Self::item_idx(MFG)
        {
            self.values[idx].clear();
        }
        if self.caps.tier == crate::streamline::GpuTier::NvidiaRtx40
            && let Some(idx) = Self::item_idx(FORCE_MFG)
        {
            self.values[idx].clear();
        }
        let mfg_on = self.value(MFG) == "1";
        if let Some(idx) = Self::item_idx(FG_TYPE) {
            let cur = self.values[idx].as_str();
            if cur.is_empty() || !self.caps.allows_fg_type(cur, mfg_on) {
                self.caps.default_fg_type(mfg_on).clone_into(&mut self.values[idx]);
            }
        }
        if let Some(idx) = Self::item_idx(FRAMEGEN) {
            let fg_type = self.value(FG_TYPE);
            let force_rtx40_3x = self.value(FORCE_MFG) == "1";
            let max_x = self.caps.max_framegen_x(fg_type, mfg_on, force_rtx40_3x);
            let cur: u32 = self.values[idx].parse().unwrap_or(0);
            if max_x == 0 {
                "0".clone_into(&mut self.values[idx]);
            } else if cur > max_x {
                self.values[idx] = max_x.to_string();
            }
        }
    }

    fn hidden(&self, row: usize) -> bool {
        let series_s = self.value(CONSOLE) == "series-s";
        ITEMS.get(row).is_some_and(|i| {
            if i.var == NV_HEAP {
                self.values[row].is_empty()
            } else if series_s {
                i.var == X_RES
            } else {
                i.var == S_RES || i.var == S_OUT
            }
        })
    }

    fn rows(&self) -> Vec<usize> {
        (0..ITEMS.len() + ACTIONS.len())
            .filter(|r| !self.hidden(*r) && self.tab.matches_row(*r))
            .collect()
    }

    fn set_tab(&mut self, tab: MenuTab) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        self.scroll = 0;
        let rows = self.rows();
        if !rows.is_empty() && !rows.contains(&self.at) {
            self.at = rows[0];
        }
        self.changed = true;
    }

    fn unsaved_count(&self) -> usize {
        ITEMS
            .iter()
            .enumerate()
            .filter(|&(i, item)| {
                item.var != NV_HEAP && self.disabled_reason(i).is_none() && self.values[i] != self.started[i]
            })
            .count()
    }

    fn step(&self, step: isize) -> usize {
        let rows = self.rows();
        let n = rows.len() as isize;
        match rows.iter().position(|r| *r == self.at) {
            Some(p) => rows[(p as isize + step).rem_euclid(n) as usize],
            None => rows.iter().copied().find(|r| *r > self.at).unwrap_or(rows[0]),
        }
    }

    fn draw_close_button(&self, c: &mut Canvas, width: u32, pct: u32, border: u32) {
        let (x0, y0, x1, y1) = close_button_rect(width, pct);
        let (fill, rim, glyph_col) = if self.hover_close {
            (theme::BADGE_PINK_BG, theme::PINK, theme::PINK)
        } else {
            (theme::WELL, theme::BORDER_SOFT, theme::MUTED)
        };
        c.fill_pill(x0, y0, x1, y1, border, fill, rim);
        c.text_center(((x0 + x1) / 2) as i32, (y0 + s(3, pct)) as i32, "X", "Segoe UI", s(11, pct) as i32, true, glyph_col, 0);
    }

    #[allow(clippy::too_many_arguments, reason = "canvas metrics, description lines, note status, and position label")]
    fn draw_footer_chrome(
        c: &mut Canvas,
        width: u32,
        height: u32,
        pct: u32,
        border: u32,
        shadow: i32,
        about: [&str; 3],
        about_col: Rgb,
        note_txt: &str,
        note_col: Rgb,
        pos_label: &str,
    ) {
        let footer_y = height.saturating_sub(s(104, pct));
        let pad_x = s(14, pct);
        let f_foot = s(11, pct) as i32;
        c.fill_rect(border, footer_y, width.saturating_sub(border), height.saturating_sub(border), theme::SURFACE);
        c.fill_rect(border, footer_y, width.saturating_sub(border), footer_y + border, theme::DIVIDER);

        let card_y0 = footer_y + s(7, pct);
        let card_y1 = card_y0 + s(52, pct);
        let card_x1 = width.saturating_sub(pad_x);
        let stripe_w = s(3, pct).max(2);
        c.fill_rect(pad_x, card_y0, card_x1, card_y1, theme::WELL);
        c.stroke_rect(pad_x, card_y0, card_x1, card_y1, border, theme::BORDER_SOFT);
        c.fill_rect(pad_x, card_y0, pad_x + stripe_w, card_y1, about_col);

        let mut fy = (card_y0 + s(5, pct)) as i32;
        let text_x = (pad_x + stripe_w + s(8, pct)) as i32;
        for line in about {
            if !line.is_empty() {
                c.text(text_x, fy, line, "Consolas", f_foot, false, about_col, shadow);
            }
            fy += s(14, pct) as i32;
        }

        let note_y = (card_y1 + s(6, pct)) as i32;
        let dot = s(5, pct).max(3);
        let dot_y = card_y1 + s(9, pct);
        c.fill_rect(pad_x, dot_y, pad_x + dot, dot_y + dot, note_col);
        c.text((pad_x + dot + s(6, pct)) as i32, note_y, note_txt, "Consolas", f_foot, note_col != theme::MUTED, note_col, shadow);

        let meta_y = (card_y1 + s(24, pct)) as i32;
        let f_meta = s(10, pct) as i32;
        c.text(pad_x as i32, meta_y, REPO, "Consolas", f_meta, false, theme::DISABLED, 0);
        if !pos_label.is_empty() {
            c.text_right(card_x1 as i32, meta_y, pos_label, "Consolas", f_meta, false, theme::MUTED, 0);
        }
    }

    fn note_color(note: &str) -> Rgb {
        if note.is_empty() {
            theme::MUTED
        } else if note.starts_with("SAVED")
            || note.starts_with("SHADER HEAP SET")
            || note.starts_with("EXPORTED")
            || note.starts_with("FILE EXPLORER")
        {
            theme::MINT
        } else if note.starts_with("COULD NOT")
            || note.starts_with("ZIP FAILED")
            || note.starts_with("EXPORT FAILED")
            || note.starts_with("IMPORT FAILED")
        {
            theme::CORAL
        } else {
            theme::AMBER
        }
    }

    fn render_menu(&self, width: u32, height: u32, pct: u32, format: DXGI_FORMAT, pitch: usize) -> Option<Vec<u8>> {
        let mut c = Canvas::new(width, height)?;
        let border = (pct / 100).max(1);
        let bar_h = bar_height(pct);
        let hdr_bot = header_bottom(pct);
        let tab_bot = tab_strip_bottom(pct);
        let list_y0 = list_first_y(pct);
        let row_h_u = list_row_height(pct);
        let row_h = row_h_u as i32;
        let (row_l, row_r) = row_bounds_x(width, pct);
        let pad_x = s(16, pct) as i32;
        let shadow = (pct / 110).max(1) as i32;
        let hdr_y = (bar_h + s(9, pct)) as i32;
        let f_row = s(12, pct) as i32;
        let f_tag = s(9, pct) as i32;
        let accent_w = s(3, pct).max(2);
        let list_h = row_h_u * (ROWS as u32);

        // Layered obsidian-plum frame, elevated header, and recessed tab strip.
        c.clear(menu_bg_color(self.value("VICTORY_MENU_OPACITY")));
        c.fill_rect(border, bar_h, width.saturating_sub(border), hdr_bot, theme::SURFACE);
        c.fill_rect(border, hdr_bot, width.saturating_sub(border), hdr_bot + border, theme::DIVIDER);
        c.fill_rect(border, hdr_bot + border, width.saturating_sub(border), tab_bot, theme::WELL);
        c.fill_rect(border, tab_bot, width.saturating_sub(border), tab_bot + border, theme::DIVIDER);

        // 1. IMPORT SAVE picker view
        if self.picking {
            let (right_hint, help) = if crate::settings_pad_mode() != crate::SettingsPadMode::Off {
                ("ESC / B: BACK", "UP/DOWN PICK  |  ENTER OR A TWICE TO IMPORT  |  RIGHT-CLICK BACK")
            } else {
                ("ESC: BACK", PICK_HELP)
            };
            c.text(pad_x, hdr_y, PICK_TITLE, "Segoe UI", s(17, pct) as i32, true, theme::TEXT, shadow);
            let (cx0, _, _, _) = close_button_rect(width, pct);
            c.text_right((cx0.saturating_sub(s(8, pct))) as i32, hdr_y + s(4, pct) as i32, right_hint, "Consolas", s(11, pct) as i32, false, theme::MUTED, shadow);
            c.text(pad_x, (bar_h + s(32, pct)) as i32, help, "Consolas", s(10, pct) as i32, false, theme::MUTED, shadow);
            self.draw_close_button(&mut c, width, pct, border);

            let bc_y = (hdr_bot + s(9, pct)) as i32;
            c.text(pad_x, bc_y, "SETTINGS", "Consolas", s(10, pct) as i32, true, theme::MUTED, 0);
            c.text(pad_x + s(58, pct) as i32, bc_y, "/", "Consolas", s(10, pct) as i32, false, theme::DISABLED, 0);
            c.text(pad_x + s(69, pct) as i32, bc_y, "IMPORT SAVE", "Consolas", s(10, pct) as i32, true, theme::CYAN, 0);

            let mut y = list_y0 as i32;
            let mut avail = ROWS;
            if self.imports.is_empty() {
                c.text(s(22, pct) as i32, y + s(4, pct) as i32, PICK_NONE, "Consolas", f_row, false, theme::AMBER, shadow);
                y += row_h;
                avail = ROWS.saturating_sub(1);
            }
            let total = self.imports.len() + 1;
            let first = keep_in_view(self.import_scroll, self.import_at, total, avail);
            for (slot, row) in (first..(first + avail).min(total)).enumerate() {
                let selected = row == self.import_at;
                let ry0 = y as u32;
                let ry1 = (y + row_h - s(1, pct) as i32).max(y) as u32;
                if selected {
                    c.fill_rect(row_l, ry0, row_r, ry1, theme::ROW_HI);
                    c.stroke_rect(row_l, ry0, row_r, ry1, border, theme::ROW_HI_BORDER);
                    c.fill_rect(row_l, ry0, row_l + accent_w, ry1, theme::PINK);
                } else if slot % 2 == 1 {
                    c.fill_rect(row_l, ry0, row_r, ry1, theme::SURFACE_ALT);
                }
                let (name, col) = match self.imports.get(row) {
                    Some(n) => (shown_name(n), if selected { theme::CYAN } else { theme::TEXT }),
                    None => (PICK_BACK.to_owned(), theme::PINK),
                };
                c.text((row_l + s(10, pct)) as i32, y + s(4, pct) as i32, &name, "Consolas", f_row, selected, col, shadow);
                y += row_h;
            }
            render_scrollbar(&mut c, width, pct, list_y0, list_h, first, avail, total);

            let note_txt = if self.note.is_empty() {
                format!("{} SAVE ARCHIVE(S) FOUND", self.imports.len())
            } else {
                self.note.clone()
            };
            let note_col = if self.note.is_empty() { theme::MUTED } else { Self::note_color(&self.note) };
            let pos_lbl = format!("{} / {}", self.import_at + 1, total);
            Self::draw_footer_chrome(&mut c, width, height, pct, border, shadow, ABOUT_PICK, theme::CYAN, &note_txt, note_col, &pos_lbl);
            c.stroke_border(border, theme::BORDER);
            c.top_gradient_bar(bar_h, theme::PINK, theme::CYAN);
            return c.pack(format, pitch);
        }

        // 2. KEY BINDINGS sub-menu view
        if let Some(b) = &self.binds {
            c.text(pad_x, hdr_y, BINDS_TITLE, "Segoe UI", s(17, pct) as i32, true, theme::TEXT, shadow);
            let (cx0, _, _, _) = close_button_rect(width, pct);
            c.text_right((cx0.saturating_sub(s(8, pct))) as i32, hdr_y + s(4, pct) as i32, "ESC: BACK", "Consolas", s(11, pct) as i32, false, theme::MUTED, shadow);
            c.text(pad_x, (bar_h + s(32, pct)) as i32, BINDS_HELP, "Consolas", s(10, pct) as i32, false, theme::MUTED, shadow);
            self.draw_close_button(&mut c, width, pct, border);

            let bc_y = (hdr_bot + s(9, pct)) as i32;
            c.text(pad_x, bc_y, "SETTINGS", "Consolas", s(10, pct) as i32, true, theme::MUTED, 0);
            c.text(pad_x + s(58, pct) as i32, bc_y, "/", "Consolas", s(10, pct) as i32, false, theme::DISABLED, 0);
            c.text(pad_x + s(69, pct) as i32, bc_y, "CONTROLS", "Consolas", s(10, pct) as i32, true, theme::MUTED, 0);
            c.text(pad_x + s(127, pct) as i32, bc_y, "/", "Consolas", s(10, pct) as i32, false, theme::DISABLED, 0);
            c.text(pad_x + s(138, pct) as i32, bc_y, "KEY BINDINGS", "Consolas", s(10, pct) as i32, true, theme::CYAN, 0);

            let (pill_x0, pill_x1) = value_pill_x(width, pct);
            let mut y = list_y0 as i32;
            let total = binds::ROWS.len() + 1;
            let first = keep_in_view(self.binds_scroll, b.at, total, ROWS);
            for (slot, row) in (first..(first + ROWS).min(total)).enumerate() {
                let selected = row == b.at;
                let ry0 = y as u32;
                let ry1 = (y + row_h - s(1, pct) as i32).max(y) as u32;
                if selected {
                    c.fill_rect(row_l, ry0, row_r, ry1, theme::ROW_HI);
                    c.stroke_rect(row_l, ry0, row_r, ry1, border, theme::ROW_HI_BORDER);
                    c.fill_rect(row_l, ry0, row_l + accent_w, ry1, theme::PINK);
                } else if slot % 2 == 1 {
                    c.fill_rect(row_l, ry0, row_r, ry1, theme::SURFACE_ALT);
                }
                match binds::ROWS.get(row) {
                    Some((name, label)) => {
                        let value = b.value(name);
                        let shown = if value.is_empty() { "NONE" } else { &value };
                        let waiting = selected && b.waiting.is_some();
                        let lbl_col = if selected { theme::TEXT } else { theme::LABEL };
                        let (val_col, pill_bg, pill_rim) = if waiting {
                            (theme::AMBER, theme::BADGE_AMBER_BG, theme::AMBER)
                        } else if shown == "NONE" {
                            (theme::MUTED, theme::WELL, theme::BORDER_SOFT)
                        } else if selected {
                            (theme::CYAN, theme::WELL, theme::CYAN)
                        } else {
                            (theme::CYAN, theme::WELL, theme::BORDER_SOFT)
                        };
                        c.text((row_l + s(10, pct)) as i32, y + s(4, pct) as i32, label, "Consolas", f_row, selected, lbl_col, shadow);
                        let py0 = ry0 + s(2, pct);
                        let py1 = ry1.saturating_sub(s(2, pct)).max(py0 + 2);
                        c.fill_pill(pill_x0, py0, pill_x1, py1, border, pill_bg, pill_rim);
                        let shown_txt = if waiting { "PRESS KEY..." } else { shown };
                        c.text_center(((pill_x0 + pill_x1) / 2) as i32, (py0 + s(2, pct)) as i32, shown_txt, "Consolas", s(11, pct) as i32, selected || waiting, val_col, shadow);
                    }
                    None => {
                        c.text((row_l + s(10, pct)) as i32, y + s(4, pct) as i32, BINDS_BACK, "Consolas", f_row, true, theme::PINK, shadow);
                    }
                }
                y += row_h;
            }
            render_scrollbar(&mut c, width, pct, list_y0, list_h, first, ROWS, total);

            let note_txt = if self.note.is_empty() {
                "SAVED TO BINDINGS.INI IMMEDIATELY"
            } else {
                &self.note
            };
            let note_col = if self.note.is_empty() { theme::MUTED } else { Self::note_color(&self.note) };
            let pos_lbl = format!("{} / {}", b.at + 1, total);
            Self::draw_footer_chrome(&mut c, width, height, pct, border, shadow, ABOUT_BINDS, theme::CYAN, note_txt, note_col, &pos_lbl);
            c.stroke_border(border, theme::BORDER);
            c.top_gradient_bar(bar_h, theme::PINK, theme::CYAN);
            return c.pack(format, pitch);
        }

        // 3. Normal settings menu header with brand title, console & GPU tier badges, and close [X].
        let (close_hint, help) = match crate::settings_pad_mode() {
            crate::SettingsPadMode::StickShortcut => ("F1 / ESC / L3+R3", "ARROWS / D-PAD / MOUSE PICK  |  TAB: CATEGORY  |  CLICK < > CHANGE"),
            crate::SettingsPadMode::MenuOnly => ("F1 / ESC / B", "ARROWS / D-PAD / MOUSE PICK  |  TAB: CATEGORY  |  CLICK < > CHANGE"),
            crate::SettingsPadMode::Off => ("F1 / ESC", "ARROWS / MOUSE PICK  |  TAB: CATEGORY  |  CLICK < > OR R-CLICK CHANGE"),
        };
        let title_main = "VICTORY-MA";
        let title_f = s(17, pct) as i32;
        c.text(pad_x, hdr_y, title_main, "Segoe UI", title_f, true, theme::TEXT, shadow);
        let main_w = c.measure_text(title_main, "Segoe UI", title_f, true);
        c.text(pad_x + main_w + s(7, pct) as i32, hdr_y + s(3, pct) as i32, "SETTINGS", "Segoe UI", s(12, pct) as i32, true, theme::CYAN, shadow);

        self.draw_close_button(&mut c, width, pct, border);
        let (close_x0, close_y0, _, close_y1) = close_button_rect(width, pct);
        let mut rx = close_x0.saturating_sub(s(6, pct));
        let (tier_lbl, tier_fg, tier_bg) = tier_badge(self.caps);
        let f_hdr_badge = s(9, pct) as i32;
        let tw = c.measure_text(tier_lbl, "Consolas", f_hdr_badge, true).max(0) as u32 + s(12, pct);
        let tx0 = rx.saturating_sub(tw);
        c.fill_pill(tx0, close_y0, rx, close_y1, border, tier_bg, blend_rgb(tier_bg, tier_fg, 55, 100));
        c.text_center(((tx0 + rx) / 2) as i32, (close_y0 + s(4, pct)) as i32, tier_lbl, "Consolas", f_hdr_badge, true, tier_fg, 0);
        rx = tx0.saturating_sub(s(6, pct));

        let console_lbl = if self.value(CONSOLE) == "series-s" { "SERIES S" } else { "SERIES X" };
        let cw = c.measure_text(console_lbl, "Consolas", f_hdr_badge, true).max(0) as u32 + s(12, pct);
        let con_x0 = rx.saturating_sub(cw);
        c.fill_pill(con_x0, close_y0, rx, close_y1, border, theme::WELL, theme::BORDER_SOFT);
        c.text_center(((con_x0 + rx) / 2) as i32, (close_y0 + s(4, pct)) as i32, console_lbl, "Consolas", f_hdr_badge, true, theme::LABEL, 0);
        rx = con_x0.saturating_sub(s(6, pct));

        let dirty = self.unsaved_count();
        if dirty > 0 {
            let dirty_lbl = format!("{dirty} EDITED");
            let dw = c.measure_text(&dirty_lbl, "Consolas", f_hdr_badge, true).max(0) as u32 + s(12, pct);
            let dx0 = rx.saturating_sub(dw);
            c.fill_pill(dx0, close_y0, rx, close_y1, border, theme::BADGE_AMBER_BG, theme::AMBER);
            c.text_center(((dx0 + rx) / 2) as i32, (close_y0 + s(4, pct)) as i32, &dirty_lbl, "Consolas", f_hdr_badge, true, theme::AMBER, 0);
        }

        c.text(pad_x, (bar_h + s(32, pct)) as i32, help, "Consolas", s(10, pct) as i32, false, theme::MUTED, shadow);
        c.text_right(width as i32 - pad_x, (bar_h + s(32, pct)) as i32, close_hint, "Consolas", s(10, pct) as i32, false, theme::DISABLED, 0);

        // Clickable category filter tabs.
        let f_tab = s(10, pct) as i32;
        for (idx, &tab) in MenuTab::ALL.iter().enumerate() {
            let (x0, y0, x1, y1) = tab_pill_rect(width, pct, idx);
            let active = tab == self.tab;
            let hovered = !active && self.hover_tab == Some(tab);
            let (fill, rim, fg) = if active {
                (theme::TAB_ACTIVE, theme::PINK, theme::TEXT)
            } else if hovered {
                (theme::TAB_HOVER, theme::BORDER, theme::CYAN)
            } else {
                (theme::SURFACE, theme::BORDER_SOFT, theme::MUTED)
            };
            c.fill_pill(x0, y0, x1, y1, border, fill, rim);
            if active {
                let under = s(2, pct).max(1);
                c.fill_gradient_h(x0 + border, y1.saturating_sub(under), x1.saturating_sub(border), y1, theme::PINK, theme::CYAN);
            }
            c.text_center(((x0 + x1) / 2) as i32, (y0 + s(5, pct)) as i32, tab.label(), "Segoe UI", f_tab, active, fg, if active { shadow } else { 0 });
        }

        // Scrollable settings / actions list.
        let rows = self.rows();
        let total = rows.len();
        let at = rows.iter().position(|r| *r == self.at).unwrap_or(0);
        let first = keep_in_view(self.scroll, at, total, ROWS);
        let streamline_configured = std::env::var_os("VICTORY_STREAMLINE_DIR").is_some();
        let (pill_x0, pill_x1) = value_pill_x(width, pct);
        let badge_x0 = pill_x1 + s(6, pct);
        let badge_x1 = row_r.saturating_sub(s(4, pct));
        let mut y = list_y0 as i32;

        for (slot, &row) in rows[first..(first + ROWS).min(total)].iter().enumerate() {
            let selected = row == self.at;
            let ry0 = y as u32;
            let ry1 = (y + row_h - s(1, pct) as i32).max(y) as u32;

            if let Some(item) = ITEMS.get(row) {
                let value = &self.values[row];
                let disabled = self.disabled_reason(row);
                let row_accent = if disabled.is_some() {
                    theme::AMBER
                } else if item.var == NV_HEAP {
                    if value.to_ascii_uppercase().contains("LOW") || value.to_ascii_uppercase().contains("DEFAULT") {
                        theme::AMBER
                    } else {
                        theme::MINT
                    }
                } else {
                    theme::PINK
                };
                if selected {
                    c.fill_rect(row_l, ry0, row_r, ry1, theme::ROW_HI);
                    c.stroke_rect(row_l, ry0, row_r, ry1, border, theme::ROW_HI_BORDER);
                    c.fill_rect(row_l, ry0, row_l + accent_w, ry1, row_accent);
                } else if slot % 2 == 1 {
                    c.fill_rect(row_l, ry0, row_r, ry1, theme::SURFACE_ALT);
                }

                let shown = if disabled.is_some() {
                    if item.var == FG_TYPE { shown_value(item, value) } else { "UNAVAILABLE".to_owned() }
                } else if item.var == S_RES {
                    large_series_s_resolution(
                        value,
                        self.value(S_OUT),
                        self.value(DLSS),
                        self.value(FG_TYPE) == "fsr4",
                        streamline_configured,
                    )
                    .unwrap_or_else(|| shown_value(item, value))
                } else if item.var == RT {
                    shown_rt_value(item, value, crate::hwrt::active_mode())
                } else if item.var == CVV {
                    let base = shown_value(item, value);
                    match crate::nvapi::status() {
                        Some(st) => format!("{base} ({st})"),
                        None => base,
                    }
                } else if item.var == DITTO_UPSCALE {
                    let base = shown_value(item, value);
                    if value == "1" {
                        if crate::streamline::ditto::dll_present() {
                            format!("{base} (DLL OK)")
                        } else {
                            format!("{base} (NO DLL)")
                        }
                    } else {
                        base
                    }
                } else if item.var == FG_TYPE && value == "ditto" && !crate::streamline::ditto::dll_present() {
                    "DITTOSR (NO DLL)".to_owned()
                } else {
                    shown_value(item, value)
                };
                let is_changed = disabled.is_none() && item.var != NV_HEAP && *value != self.started[row];
                let is_live = disabled.is_none() && live(item);
                let lbl_col = if disabled.is_some() {
                    theme::DISABLED
                } else if selected {
                    theme::TEXT
                } else {
                    theme::LABEL
                };
                c.text((row_l + s(10, pct)) as i32, y + s(4, pct) as i32, label_of(item), "Consolas", f_row, selected && disabled.is_none(), lbl_col, shadow);

                let val_col = if disabled.is_some() {
                    theme::DISABLED
                } else if item.var == NV_HEAP {
                    if shown.contains("LOW") || shown.contains("DEFAULT") {
                        theme::AMBER
                    } else {
                        theme::MINT
                    }
                } else {
                    match shown.as_str() {
                        "ON" | "ON + BOOST" | "2X" | "3X" | "4X" | "5X" | "6X (MOST)" | "HARDWARE" => theme::MINT,
                        "OFF" | "0% (OFF)" | "0 (OFF)" | "NOT SET" => theme::MUTED,
                        "DLSS" | "FSR 3" | "FSR 4" | "MVFG (ANY GPU)" | "DITTOSR (DLL)"
                        | "QUALITY" | "BALANCED" | "PERFORMANCE" | "ULTRA PERFORMANCE"
                        | "DLAA (NATIVE)" | "NATIVE AA" | "3840X2160" | "2560X1440" | "1280X720 (THE GAME)"
                        | "1113X626" | "960X540" | "640X360 (FASTEST)" | "ENTER OPENS" | "SOFTWARE" => theme::CYAN,
                        "DITTOSR (NO DLL)" => theme::AMBER,
                        _ if item.var == DITTO_UPSCALE && shown.contains("NO DLL") => theme::AMBER,
                        _ if item.var == DITTO_UPSCALE && shown.starts_with("ON") => theme::MINT,
                        _ if item.var == RT => theme::AMBER,
                        _ if item.var == S_RES => theme::CYAN,
                        _ if item.var == CVV && shown.starts_with("ON") => theme::MINT,
                        _ => theme::TEXT,
                    }
                };

                let py0 = ry0 + s(2, pct);
                let py1 = ry1.saturating_sub(s(2, pct)).max(py0 + 2);
                let pill_fill = if selected && disabled.is_none() {
                    theme::BG
                } else {
                    theme::WELL
                };
                let pill_rim = if disabled.is_some() {
                    theme::BORDER_SOFT
                } else if selected {
                    blend_rgb(theme::BORDER, val_col, 55, 100)
                } else {
                    theme::BORDER_SOFT
                };
                c.fill_pill(pill_x0, py0, pill_x1, py1, border, pill_fill, pill_rim);

                let center_x = ((pill_x0 + pill_x1) / 2) as i32;
                let text_col = val_col;
                if item.var == NV_HEAP {
                    let avail_w = (pill_x1.saturating_sub(pill_x0).saturating_sub(s(12, pct))) as i32;
                    let mut vf = s(11, pct) as i32;
                    if c.measure_text(&shown, "Consolas", vf, selected) > avail_w {
                        vf = s(9, pct) as i32;
                    }
                    c.text_center(center_x, (py0 + s(2, pct)) as i32, &shown, "Consolas", vf, selected, text_col, shadow);
                } else if item.var == BINDS {
                    let lbl = "OPEN KEY BINDINGS  >";
                    c.text_center(center_x, (py0 + s(2, pct)) as i32, lbl, "Consolas", s(11, pct) as i32, selected, if selected { theme::TEXT } else { theme::CYAN }, shadow);
                } else {
                    let arrow_col = if disabled.is_some() {
                        theme::DISABLED
                    } else if selected {
                        theme::CYAN
                    } else {
                        theme::MUTED
                    };
                    let arrow_pad = s(8, pct) as i32;
                    let arrow_y = (py0 + s(2, pct)) as i32;
                    let f_arrow = s(11, pct) as i32;
                    c.text(pill_x0 as i32 + arrow_pad, arrow_y, "<", "Consolas", f_arrow, selected, arrow_col, 0);
                    c.text_right(pill_x1 as i32 - arrow_pad, arrow_y, ">", "Consolas", f_arrow, selected, arrow_col, 0);
                    let avail_w = pill_x1.saturating_sub(pill_x0).saturating_sub(s(36, pct)) as i32;
                    let bold_val = selected && disabled.is_none();
                    let mut vf = s(11, pct) as i32;
                    if c.measure_text(&shown, "Consolas", vf, bold_val) > avail_w {
                        vf = s(10, pct) as i32;
                    }
                    if c.measure_text(&shown, "Consolas", vf, bold_val) > avail_w {
                        vf = s(9, pct) as i32;
                    }
                    let vy_off = if vf < s(11, pct) as i32 { s(3, pct) } else { s(2, pct) };
                    c.text_center(center_x, (py0 + vy_off) as i32, &shown, "Consolas", vf, bold_val, text_col, shadow);
                }

                let badge = if item.var == NV_HEAP && (shown.contains("DEFAULT") || shown.contains("LOW")) {
                    Some(("ADMIN", theme::AMBER, theme::BADGE_AMBER_BG))
                } else if is_changed {
                    Some((if is_live { "*LIVE" } else { "*" }, theme::AMBER, theme::BADGE_AMBER_BG))
                } else if is_live {
                    Some(("LIVE", theme::MINT, theme::BADGE_LIVE_BG))
                } else {
                    None
                };
                if let Some((tag, tag_fg, tag_bg)) = badge {
                    let by0 = ry0 + s(3, pct);
                    let by1 = ry1.saturating_sub(s(3, pct)).max(by0 + 2);
                    c.fill_pill(badge_x0, by0, badge_x1, by1, border, tag_bg, blend_rgb(tag_bg, tag_fg, 48, 100));
                    c.text_center(((badge_x0 + badge_x1) / 2) as i32, (by0 + s(2, pct)) as i32, tag, "Consolas", f_tag, true, tag_fg, 0);
                }
            } else {
                let act_idx = row - ITEMS.len();
                let (tag, act_col, tag_bg) = action_badge(act_idx);
                if selected {
                    c.fill_rect(row_l, ry0, row_r, ry1, theme::ROW_HI);
                    c.stroke_rect(row_l, ry0, row_r, ry1, border, blend_rgb(theme::ROW_HI_BORDER, act_col, 45, 100));
                    c.fill_rect(row_l, ry0, row_l + accent_w, ry1, act_col);
                } else {
                    c.fill_rect(row_l, ry0, row_r, ry1, if slot % 2 == 1 { theme::SURFACE_ALT } else { theme::BG });
                }
                c.text((row_l + s(10, pct)) as i32, y + s(4, pct) as i32, ">", "Consolas", f_row, true, act_col, 0);
                let txt_col = if selected { theme::TEXT } else { act_col };
                c.text((row_l + s(22, pct)) as i32, y + s(4, pct) as i32, ACTIONS[act_idx], "Consolas", f_row, true, txt_col, shadow);
                let by0 = ry0 + s(3, pct);
                let by1 = ry1.saturating_sub(s(3, pct)).max(by0 + 2);
                c.fill_pill(badge_x0, by0, badge_x1, by1, border, tag_bg, blend_rgb(tag_bg, act_col, 50, 100));
                c.text_center(((badge_x0 + badge_x1) / 2) as i32, (by0 + s(2, pct)) as i32, tag, "Consolas", f_tag, true, act_col, 0);
            }
            y += row_h;
        }
        render_scrollbar(&mut c, width, pct, list_y0, list_h, first, ROWS, total);

        // Per-item description card + Footer
        let (about, about_col): ([&str; 3], _) = if self.at == ITEMS.len() + PRELOAD {
            (ABOUT_PRELOAD, theme::CYAN)
        } else if self.at == ITEMS.len() + CLEAR {
            (ABOUT_CLEAR, theme::AMBER)
        } else if self.at == ITEMS.len() + EXPORT {
            (ABOUT_EXPORT, theme::CYAN)
        } else if self.at == ITEMS.len() + IMPORT {
            (ABOUT_IMPORT, theme::CYAN)
        } else if self.at == ITEMS.len() + LOGS {
            (ABOUT_LOGS, theme::CYAN)
        } else if let Some(reason) = self.disabled_reason(self.at) {
            let mut lines = ITEMS.get(self.at).map_or([""; 3], |i| about_item(i.var));
            lines[2] = reason;
            (lines, theme::AMBER)
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == MFG) {
            (ABOUT_MFG, theme::AMBER)
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == S_RES) {
            (ABOUT_S_RES, theme::CYAN)
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == FORCE_MFG) {
            (ABOUT_FORCE_MFG, theme::AMBER)
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == "VICTORY_SHADOW_LIFT") {
            (ABOUT_SHADOW_LIFT, theme::CYAN)
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == "VICTORY_EXPOSURE") {
            (ABOUT_EXPOSURE, theme::CYAN)
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == DLSS)
            && !matches!(self.values[self.at].as_str(), "" | "off")
            && !streamline_configured
        {
            (ABOUT_NO_DLSS, theme::AMBER)
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == FRAMEGEN && !live(i))
            && !matches!(self.values[self.at].as_str(), "" | "0")
        {
            (ABOUT_FRAMEGEN_RESTART, theme::AMBER)
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == REFLEX)
            && !matches!(self.values[self.at].as_str(), "" | "off")
            && !streamline_configured
        {
            (ABOUT_NO_DLSS, theme::AMBER)
        } else if ITEMS.get(self.at).is_some_and(|i| i.var == REFLEX && !live(i))
            && !matches!(self.values[self.at].as_str(), "" | "off")
        {
            (ABOUT_REFLEX_RESTART, theme::AMBER)
        } else if self.at == ITEMS.len() + SAVE_RESTART {
            (ABOUT_SAVE_RESTART, theme::PINK)
        } else if self.at == ITEMS.len() + SAVE_NEXT {
            (ABOUT_SAVE_NEXT, theme::CYAN)
        } else if self.at == ITEMS.len() + SAVE_QUIT {
            (ABOUT_SAVE_QUIT, theme::PINK)
        } else if self.at == ITEMS.len() + RESET {
            (ABOUT_RESET, theme::AMBER)
        } else if self.at == ITEMS.len() + CLOSE {
            (ABOUT_CLOSE, theme::MUTED)
        } else {
            (ITEMS.get(self.at).map_or([""; 3], |i| about_item(i.var)), theme::CYAN)
        };
        let note_txt = if self.note.is_empty() {
            "* = CHANGED (AUTO-SAVED, APPLIES NEXT START UNLESS LIVE)"
        } else {
            &self.note
        };
        let pos_lbl = if total > 0 {
            format!("{}  |  {} / {}", self.tab.label(), at + 1, total)
        } else {
            self.tab.label().to_owned()
        };
        Self::draw_footer_chrome(
            &mut c,
            width,
            height,
            pct,
            border,
            shadow,
            about,
            about_col,
            note_txt,
            Self::note_color(&self.note),
            &pos_lbl,
        );
        c.stroke_border(border, theme::BORDER);
        c.top_gradient_bar(bar_h, theme::PINK, theme::CYAN);

        c.pack(format, pitch)
    }

    fn render_pill(line: &str, buf_w: u32, buf_h: u32, pct: u32, format: DXGI_FORMAT, pitch: usize) -> Option<Vec<u8>> {
        let (pw, ph) = pill_size_for(line, pct);
        let mut c = Canvas::new(buf_w, buf_h)?;
        let border = (pct / 100).max(1);
        let bar_h = s(2, pct).max(2);
        let stripe_w = s(3, pct).max(2);
        let shadow = (pct / 110).max(1) as i32;
        let has_fg = line.contains("FG:");

        c.clear(theme::BG);
        c.fill_rect(0, 0, pw, ph, theme::SURFACE);
        c.fill_rect(border, bar_h, border + stripe_w, ph.saturating_sub(border), if has_fg { theme::MINT } else { theme::CYAN });
        c.stroke_rect(0, 0, pw, ph, border, theme::BORDER);
        c.fill_gradient_h(0, 0, pw, bar_h, theme::PINK, theme::CYAN);

        if let Some(rest) = line.strip_prefix("FPS:") {
            let (fps_part, fg_part) = match rest.split_once("FG:") {
                Some((l, r)) => (l.trim(), Some(r.trim())),
                None => (rest.trim(), None),
            };
            let mut x = (border + stripe_w + s(8, pct)) as i32;
            let f_lbl = s(10, pct) as i32;
            let f_val = s(14, pct) as i32;
            c.text(x, (bar_h + s(9, pct)) as i32, "FPS", "Segoe UI", f_lbl, true, theme::MUTED, 0);
            x += c.measure_text("FPS", "Segoe UI", f_lbl, true) + s(6, pct) as i32;
            c.text(x, (bar_h + s(6, pct)) as i32, fps_part, "Consolas", f_val, true, theme::TEXT, shadow);
            if let Some(fg_val) = fg_part {
                x += c.measure_text(fps_part, "Consolas", f_val, true) + s(10, pct) as i32;
                let dx = x.max(0) as u32;
                c.fill_rect(dx, bar_h + s(6, pct), dx + border, ph.saturating_sub(s(6, pct)), theme::DIVIDER);
                let bx0 = dx + border + s(8, pct);
                let bw = s(23, pct);
                let by0 = bar_h + s(7, pct);
                let by1 = ph.saturating_sub(s(6, pct)).max(by0 + 2);
                c.fill_pill(bx0, by0, bx0 + bw, by1, border, theme::BADGE_LIVE_BG, blend_rgb(theme::BADGE_LIVE_BG, theme::MINT, 55, 100));
                c.text_center((bx0 + bw / 2) as i32, (by0 + s(2, pct)) as i32, "FG", "Consolas", s(9, pct) as i32, true, theme::MINT, 0);
                let fx = (bx0 + bw + s(6, pct)) as i32;
                c.text(fx, (bar_h + s(6, pct)) as i32, fg_val, "Consolas", f_val, true, theme::MINT, shadow);
            }
        } else {
            c.text(s(10, pct) as i32, (bar_h + s(6, pct)) as i32, line, "Consolas", s(14, pct) as i32, true, theme::CYAN, shadow);
        }
        c.pack(format, pitch)
    }

    fn hear_binding(&mut self) {
        let Some(b) = self.binds.as_mut() else { return };
        let Some(vk) = b.heard() else { return };
        let (name, label) = binds::ROWS[b.at];
        let key = binds::name(vk);
        let shown_key = if key.is_empty() { "NONE".to_owned() } else { key.to_ascii_uppercase() };
        self.note = if b.set(name, &key) {
            format!("{label}: {shown_key}")
        } else {
            "COULD NOT SAVE BINDINGS.INI".to_owned()
        };
        self.note = self.note.chars().take(COLUMNS as usize).collect();
        self.changed = true;
    }

    fn change(&mut self, i: usize, step: isize) -> bool {
        if let Some(reason) = self.disabled_reason(i) {
            self.note = reason.chars().take(COLUMNS as usize).collect();
            return false;
        }
        let item = &ITEMS[i];
        if item.var == NV_HEAP {
            "PRESS ENTER / A TO SET 2048 MB (ADMIN PROMPT)".clone_into(&mut self.note);
            return false;
        }
        let n = item.values().len() as isize;
        let now = index_of(item, &self.values[i]).map_or(-1, |x| x as isize);
        let dir = if step >= 0 { 1 } else { -1 };
        let mut next = if now < 0 { if step > 0 { 0 } else { n - 1 } } else { (now + step).rem_euclid(n) };
        for _ in 0..n {
            if self.value_allowed(item.var, item.values()[next as usize].0) {
                break;
            }
            next = (next + dir).rem_euclid(n);
        }
        if !self.value_allowed(item.var, item.values()[next as usize].0) {
            return false;
        }
        self.values[i] = item.values()[next as usize].0.to_owned();
        if item.var == PERF_PRESET {
            self.apply_perf_preset();
        }
        self.clamp_for_caps();
        if live(item) {
            self.apply_live(i);
        }
        self.note.clear();
        if item.var == FRAMEGEN && !live(item) && !matches!(self.values[i].as_str(), "" | "0") {
            "RESTART REQUIRED TO ENABLE FRAME GENERATION".clone_into(&mut self.note);
        }
        if item.var == REFLEX && !live(item) && !matches!(self.values[i].as_str(), "" | "off") {
            "RESTART REQUIRED TO ENABLE NVIDIA REFLEX".clone_into(&mut self.note);
        }
        if item.var == S_OUT && self.values[i] == "4k" {
            S_OUT_4K_NOTE.clone_into(&mut self.note);
        }
        self.match_series_s(item.var);
        true
    }

    fn match_series_s(&mut self, changed: &str) {
        let upscaler_var = if self.caps.dlss { DLSS } else { FSR };
        let (Some(up), Some(res)) = (Self::item_idx(upscaler_var), Self::item_idx(S_RES)) else {
            return;
        };
        if self.value(CONSOLE) != "series-s" {
            return;
        }
        if matches!(self.values[up].as_str(), "dlaa" | "native") {
            "quality".clone_into(&mut self.values[up]);
            "720".clone_into(&mut self.values[res]);
            return;
        }
        let off = matches!(self.values[up].as_str(), "" | "off");
        if changed == upscaler_var {
            let size = S_MODES.iter().find(|(_, m)| *m == self.values[up]).map_or("720", |(s, _)| *s);
            size.clone_into(&mut self.values[res]);
        } else if changed == S_RES
            && !(off && self.values[res] == "720")
            && let Some((_, mode)) = S_MODES.iter().find(|(s, _)| *s == self.values[res])
        {
            (*mode).clone_into(&mut self.values[up]);
        }
    }

    fn apply_perf_preset(&mut self) {
        let turning_on = self.value(PERF_PRESET) == "1";
        if turning_on {
            let prev_dlss = self.value(DLSS).to_owned();
            let prev_fsr = self.value(FSR).to_owned();
            let prev_drop = self.value("VICTORY_TEXTURE_DROP").to_owned();
            // SAFETY: serialised menu updates on the presenter thread.
            unsafe {
                std::env::set_var("VICTORY_PERF_BACKUP_DLSS", &prev_dlss);
                std::env::set_var("VICTORY_PERF_BACKUP_FSR", &prev_fsr);
                std::env::set_var("VICTORY_PERF_BACKUP_DROP", &prev_drop);
            }
            if self.caps.dlss
                && let Some(idx) = Self::item_idx(DLSS)
            {
                "performance".clone_into(&mut self.values[idx]);
                self.match_series_s(DLSS);
            } else if self.caps.fsr_upscale
                && let Some(idx) = Self::item_idx(FSR)
            {
                "performance".clone_into(&mut self.values[idx]);
                self.match_series_s(FSR);
            }
            if let Some(drop_idx) = Self::item_idx("VICTORY_TEXTURE_DROP") {
                "1".clone_into(&mut self.values[drop_idx]);
                self.apply_live(drop_idx);
            }
        } else {
            let b_dlss = get("VICTORY_PERF_BACKUP_DLSS");
            let b_fsr = get("VICTORY_PERF_BACKUP_FSR");
            let b_drop = get("VICTORY_PERF_BACKUP_DROP");
            if self.caps.dlss
                && !b_dlss.is_empty()
                && let Some(idx) = Self::item_idx(DLSS)
            {
                self.values[idx] = b_dlss;
                self.match_series_s(DLSS);
            }
            if self.caps.fsr_upscale
                && !b_fsr.is_empty()
                && let Some(idx) = Self::item_idx(FSR)
            {
                self.values[idx] = b_fsr;
                self.match_series_s(FSR);
            }
            if let Some(drop_idx) = Self::item_idx("VICTORY_TEXTURE_DROP") {
                self.values[drop_idx] = b_drop;
                self.apply_live(drop_idx);
            }
            // SAFETY: serialised menu updates on the presenter thread.
            unsafe {
                std::env::remove_var("VICTORY_PERF_BACKUP_DLSS");
                std::env::remove_var("VICTORY_PERF_BACKUP_FSR");
                std::env::remove_var("VICTORY_PERF_BACKUP_DROP");
            }
        }
    }

    fn apply_live(&self, i: usize) {
        let (var, value) = (ITEMS[i].var, &self.values[i]);
        // SAFETY: live variables are read at each use; Windows serialises env block access.
        unsafe {
            if value.is_empty() {
                std::env::remove_var(var);
            } else {
                std::env::set_var(var, value);
            }
            if var == "VICTORY_VEHICLE_AUTO_CENTER" {
                if value.is_empty() {
                    std::env::set_var("VICTORY_VEHICLE_MOUSE_AUTOCENTER", "0");
                } else {
                    std::env::set_var("VICTORY_VEHICLE_MOUSE_AUTOCENTER", value);
                }
            }
        }
        match var {
            "VICTORY_MENU_FRAMEGEN" => crate::streamline::set_framegen(value.parse().unwrap_or(0)),
            REFLEX => crate::streamline::set_reflex_mode(value),
            "VICTORY_ANTILAG2" => crate::antilag::set_enabled(value == "1"),
            "VICTORY_EVEN_PACING" => crate::frame::set_even_pacing(value == "1"),
            "VICTORY_FPS_LINE" => fps_line_on().store(value != "0", Ordering::Relaxed),
            HUD_SIDE => hud_right().store(value == "right", Ordering::Relaxed),
            "VICTORY_PANEL" => super::panel::shown().store(value == "1", Ordering::Relaxed),
            "VICTORY_ADVISOR" => super::panel::advisor_shown().store(value == "1", Ordering::Relaxed),
            "VICTORY_KEY_STICK_MENU" => crate::set_key_stick_menu(value),
            FIRST_PERSON => crate::firstperson::set(value == "1"),
            SHARPEN => crate::sharpen::set(value),
            SHARPENER => crate::sharpen::set_sharpener(value),
            _ => {
                let _ = crate::title_settings::set_live_env(var, value);
            }
        }
    }

    fn save(&mut self) -> bool {
        let Some(path) = settings_file() else {
            self.note = "NO FOLDER FOR THE SETTINGS FILE".to_owned();
            return false;
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut kept: Vec<(String, String)> = read_text_lossy(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once('=').map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned())))
            .filter(|(k, _)| k.starts_with("VICTORY_"))
            .collect();
        for (i, item) in ITEMS.iter().enumerate() {
            if item.var == NV_HEAP || self.values[i] == self.started[i] {
                continue;
            }
            if item.var == RT {
                // Save clean hardware/software switches so hardware RT never leaves a stale
                // `VICTORY_BVH_BUILDER=1` entry behind.
                kept.retain(|(k, _)| k != RT && k != "VICTORY_HW_RT" && k != "VICTORY_BVH_BUILDER");
                let (hw, sw) = match self.values[i].as_str() {
                    "hardware" => ("1", ""),
                    "software" => ("", "1"),
                    _ => ("", ""),
                };
                kept.push(("VICTORY_HW_RT".to_owned(), hw.to_owned()));
                kept.push(("VICTORY_BVH_BUILDER".to_owned(), sw.to_owned()));
                continue;
            }
            if item.var == "VICTORY_VEHICLE_AUTO_CENTER" {
                kept.retain(|(k, _)| k != "VICTORY_VEHICLE_AUTO_CENTER" && k != "VICTORY_VEHICLE_MOUSE_AUTOCENTER");
                let v = self.values[i].as_str();
                kept.push(("VICTORY_VEHICLE_AUTO_CENTER".to_owned(), if v == "1" { "1" } else { "" }.to_owned()));
                kept.push(("VICTORY_VEHICLE_MOUSE_AUTOCENTER".to_owned(), if v.is_empty() { "" } else { v }.to_owned()));
                continue;
            }
            kept.retain(|(k, _)| k != item.var);
            kept.push((item.var.to_owned(), self.values[i].clone()));
        }
        kept.retain(|(k, _)| !k.starts_with("VICTORY_PERF_BACKUP_"));
        if self.value(PERF_PRESET) == "1" {
            for bkey in ["VICTORY_PERF_BACKUP_DLSS", "VICTORY_PERF_BACKUP_FSR", "VICTORY_PERF_BACKUP_DROP"] {
                let bval = get(bkey);
                if !bval.is_empty() {
                    kept.push((bkey.to_owned(), bval));
                }
            }
        }
        let mut text = String::from("# Saved by the F1 menu; applied over the play settings at every start (an empty value: unset).\r\n");
        for (k, v) in &kept {
            text.push_str(&format!("{k}={v}\r\n"));
        }
        match share::store(&path, &text) {
            Ok(()) => {
                tracing::info!(path = %path.display(), "settings menu: saved");
                self.started = self.values.clone();
                self.note = if std::env::var_os("VICTORY_MENU_FILE").is_some() {
                    "SAVED. APPLIES AT THE NEXT START"
                } else {
                    "SAVED. APPLIES WHEN VICTORY.EXE STARTS THE GAME"
                }
                .to_owned();
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "settings menu: not saved");
                self.note = "COULD NOT SAVE THE SETTINGS FILE".to_owned();
                false
            }
        }
    }

    fn restart(&mut self, then: Then) {
        self.restart_as(then, false);
    }

    fn restart_as(&mut self, then: Then, own_command: bool) {
        if std::env::var_os("VICTORY_MENU_PLAY").is_none()
            && !(own_command && std::env::current_exe().is_ok())
        {
            self.note = "SAVED. START THE LAUNCHER AGAIN YOURSELF".to_owned();
            return;
        }
        self.pending_restart = Some((then, own_command));
        self.note = "RESTARTING...".to_owned();
    }

    fn warmup(&mut self) {
        static BEGAN: OnceLock<std::time::Instant> = OnceLock::new();
        static DONE: AtomicBool = AtomicBool::new(false);
        static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let Some(seconds) = warmup_seconds() else { return };
        if DONE.load(Ordering::Relaxed) {
            return;
        }
        let ever = crate::list::draws_ever();
        let this_frame = ever.saturating_sub(LAST.swap(ever, Ordering::Relaxed));
        if BEGAN.get().is_none() && this_frame < SCENE_DRAWS {
            return;
        }
        if BEGAN.get_or_init(std::time::Instant::now).elapsed() < Duration::from_secs(seconds) {
            return;
        }
        DONE.store(true, Ordering::Relaxed);
        let mark = std::path::PathBuf::from(get("VICTORY_WARMUP_MARK"));
        let marked = mark.as_os_str().is_empty() || mark_written(&mark);
        if marked {
            tracing::info!(seconds, mark = %mark.display(), "first start of this victory.exe: warmed up; the game starts again");
            self.restart(Then::Play);
        } else {
            tracing::warn!(mark = %mark.display(), "first start: the warmed mark could not be written; the game goes on, no restart");
            self.note = "WARMED UP, BUT THE MARK WOULD NOT WRITE: THIS RUN GOES ON".to_owned();
        }
    }

    fn read_imports(&mut self) {
        let picked = self.imports.get(self.import_at).cloned();
        self.imports = crate::save_share::share().map(|s| crate::save_share::exports(&s)).unwrap_or_default();
        self.import_at = picked.and_then(|p| self.imports.iter().position(|n| *n == p)).unwrap_or(0);
    }

    /// Zips the logs for a bug report into `reports` in the home folder and shows the zip in
    /// File Explorer, on a thread of its own: level-9 deflate of a long play log takes a while,
    /// and the game keeps drawing meanwhile. The outcome goes to the log and the menu note.
    fn zip_logs(&mut self) {
        let Some(home) = crate::log_zip::home() else {
            self.note = "NO HOME FOLDER FOR THE LOGS IN THIS START".to_owned();
            return;
        };
        let titles: Vec<_> = crate::save_share::data().into_iter().collect();
        let current = crate::log_zip::current_log();
        let zipping = std::thread::Builder::new().name("victory-log-zip".to_owned()).spawn(move || {
            // In the game a log is tailed at a lower cap than the command's: the zip is built
            // in the game's own memory.
            let outcome = crate::log_zip::make_capped(&home, &titles, current.as_deref(), crate::log_zip::MOST_IN_GAME, crate::log_zip::TAIL);
            match &outcome {
                Ok((zip, names)) => {
                    if names.is_empty() {
                        tracing::warn!(zip = %zip.display(), "settings menu: the logs zip holds no log file");
                    }
                    tracing::info!(zip = %zip.display(), files = ?names, "settings menu: logs zipped for a report");
                }
                Err(e) => tracing::warn!(error = %e, home = %home.display(), "settings menu: logs not zipped"),
            }
            let (note, show) = zip_note(&outcome);
            if let (true, Ok((zip, _))) = (show, &outcome) {
                crate::log_zip::show(zip);
            }
            *ZIP_DONE.lock().unwrap_or_else(|e| e.into_inner()) = Some(note);
        });
        self.note = match zipping {
            Ok(_) => ZIPPING_LOGS,
            Err(_) => "THE LOGS COULD NOT BE ZIPPED",
        }
        .to_owned();
    }

    /// Launches an elevated `victory nv-profile --mb 2048` via Windows UAC on a
    /// background thread so the present loop never stalls waiting on the prompt.
    fn apply_nv_heap(&mut self, confirmed: bool) {
        if NV_HEAP_RUNNING.load(Ordering::Acquire) {
            self.note = "ADMIN PROMPT ALREADY OPEN...".to_owned();
            return;
        }
        let current = self.value(NV_HEAP).to_ascii_uppercase();
        let already_target = current.starts_with(&format!("{NV_HEAP_TARGET_MB} MB"))
            && (current.contains("(OK)") || current.contains("(SET"));
        if already_target && !confirmed {
            self.note = CONFIRM_NV_HEAP_REAPPLY.to_owned();
            return;
        }
        let Some(exe) = resolve_nv_profile_exe() else {
            self.note = format!("RUN ADMIN: VICTORY NV-PROFILE --MB {NV_HEAP_TARGET_MB}");
            return;
        };
        if NV_HEAP_RUNNING.swap(true, Ordering::AcqRel) {
            self.note = "ADMIN PROMPT ALREADY OPEN...".to_owned();
            return;
        }
        let script = build_nv_profile_uac_script(&exe.to_string_lossy(), NV_HEAP_TARGET_MB);
        let encoded = encode_powershell_command(&script);
        let spawned = std::thread::Builder::new().name("victory-nv-profile".to_owned()).spawn(move || {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let status = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-WindowStyle", "Hidden", "-ExecutionPolicy", "Bypass", "-EncodedCommand", &encoded])
                .creation_flags(CREATE_NO_WINDOW)
                .status();
            let code = match status {
                Ok(s) => s.code(),
                Err(e) => {
                    tracing::warn!(error = %e, "settings menu: failed to start elevated nv-profile prompt");
                    None
                }
            };
            match code {
                Some(0) => tracing::info!(mb = NV_HEAP_TARGET_MB, "settings menu: NVIDIA shader heap updated via UAC"),
                Some(1223) => tracing::info!("settings menu: NVIDIA shader heap UAC prompt cancelled"),
                other => tracing::warn!(exit_code = ?other, mb = NV_HEAP_TARGET_MB, "settings menu: elevated nv-profile exited non-zero"),
            }
            let result = nv_heap_outcome(code, NV_HEAP_TARGET_MB);
            *NV_HEAP_DONE.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
            NV_HEAP_RUNNING.store(false, Ordering::Release);
        });
        if spawned.is_ok() {
            self.note = format!("OPENING ADMIN PROMPT (SET {NV_HEAP_TARGET_MB} MB)...");
        } else {
            NV_HEAP_RUNNING.store(false, Ordering::Release);
            self.note = format!("RUN ADMIN: VICTORY NV-PROFILE --MB {NV_HEAP_TARGET_MB}");
        }
    }

    fn share_settings(&mut self, export: bool) {
        let result = (|| {
            let Some(path) = share::choose(export)? else {
                return Ok("SETTINGS FILE DIALOG CANCELLED".to_owned());
            };
            let mut bindings = binds::Binds::profile();
            if export {
                share::write(&path, &self.values, bindings.as_ref())?;
                return Ok("SETTINGS EXPORTED".to_owned());
            }
            let profile = share::read(&path)?;
            if !profile.bindings.is_empty() && bindings.is_none() {
                return Err(std::io::Error::other("no local bindings file"));
            }
            let previous = self.values.clone();
            for (index, value) in profile.settings {
                self.values[index] = value;
            }
            self.clamp_for_caps();
            let changed: Vec<_> = self.values.iter().zip(&previous).enumerate()
                .filter_map(|(i, (after, before))| (after != before).then_some(i))
                .collect();
            if !changed.is_empty() && !self.save() {
                self.values = previous;
                return Err(std::io::Error::other("could not save imported settings"));
            }
            let mut restart = 0;
            for &i in &changed {
                if live(&ITEMS[i]) {
                    self.apply_live(i);
                } else {
                    restart += 1;
                }
            }
            if !profile.bindings.is_empty() && bindings.as_mut().is_some_and(|binds| !binds.import(&profile.bindings)) {
                return Err(std::io::Error::other("settings saved but bindings could not be written"));
            }
            let binds = profile.bindings.len();
            Ok(format!("IMPORTED {} SETTINGS, {binds} BINDINGS, {restart} NEED RESTART", changed.len()))
        })();
        self.note = match result {
            Ok(note) => note,
            Err(error) => {
                tracing::warn!(%error, export, "settings profile operation failed");
                format!("SETTINGS FILE ERROR: {error}").chars().take(COLUMNS as usize).collect()
            }
        };
    }

    fn export_save(&mut self) {
        let (Some(data), Some(share)) = (crate::save_share::data(), crate::save_share::share()) else {
            self.note = "SAVE FOLDERS NOT KNOWN IN THIS START".to_owned();
            return;
        };
        let name = format!("save {}", crate::save_share::stamp());
        match crate::save_share::export(&data, &share, &name) {
            Ok(to) => {
                tracing::info!(to = %to.display(), "settings menu: save exported");
                let file = to
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| format!("{name}.zip"));
                self.note = format!("EXPORTED TO SAVES: {}", shown_name(&file))
                    .chars()
                    .take(COLUMNS as usize)
                    .collect();
                self.read_imports();
            }
            Err(e) => {
                tracing::warn!(error = %e, share = %share.display(), "settings menu: save not exported");
                self.note = if e.kind() == std::io::ErrorKind::NotFound {
                    "NOTHING TO EXPORT: THE GAME HAS NOT SAVED YET"
                } else {
                    "EXPORT FAILED: THE GAME FOLDER CANNOT BE WRITTEN"
                }
                .to_owned();
            }
        }
    }

    fn import_save(&mut self) {
        let (Some(data), Some(share)) = (crate::save_share::data(), crate::save_share::share()) else {
            self.note = "SAVE FOLDERS NOT KNOWN IN THIS START".to_owned();
            return;
        };
        let Some(name) = self.imports.get(self.import_at).cloned() else {
            self.note = "NO SAVE TO IMPORT: PUT ONE IN SAVES FIRST".to_owned();
            return;
        };
        if let Err(e) = crate::save_share::stage(&data, &share, &name) {
            tracing::warn!(error = %e, name, "settings menu: save import not staged");
            self.note = if e.kind() == std::io::ErrorKind::NotFound {
                "IMPORT FAILED: NO SAVE IN THAT ZIP"
            } else {
                "IMPORT FAILED: THAT ZIP IS DAMAGED OR NOT A SAVE"
            }
            .to_owned();
            return;
        }
        tracing::info!(name, "settings menu: save import staged; put in place at the next start");
        self.note.clear();
        self.restart_as(Then::Play, true);
        if !self.note.is_empty() {
            self.note = "IMPORTED, BUT THE RESTART FAILED: CLOSE THE GAME NOW".to_owned();
        }
    }

    /// Removes the settings file and resets values and live toggles back to play defaults.
    fn reset(&mut self) {
        if let Some(path) = settings_file() {
            self.reset_at(&path);
        } else {
            self.note = "RESET. PLAY DEFAULTS AT THE NEXT START".to_owned();
        }
    }

    fn reset_at(&mut self, path: &std::path::Path) {
        if let Err(e) = std::fs::remove_file(path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(error = %e, path = %path.display(), "settings menu: could not remove settings file");
            self.note = "COULD NOT RESET THE SETTINGS FILE".to_owned();
            return;
        }
        let defaults: Vec<String> = ITEMS
            .iter()
            .enumerate()
            .map(|(idx, i)| {
                if i.var == NV_HEAP {
                    self.values[idx].clone()
                } else {
                    default_value(i).to_owned()
                }
            })
            .collect();
        self.values = defaults;
        self.clamp_for_caps();
        self.started = self.values.clone();
        for (i, item) in ITEMS.iter().enumerate() {
            if live(item) {
                self.apply_live(i);
            }
        }
        self.note = "RESET. PLAY DEFAULTS AT THE NEXT START".to_owned();
    }

    fn change_and_save(&mut self, i: usize, step: isize) {
        if !self.change(i, step) {
            return;
        }
        if self.save() && live(&ITEMS[i]) {
            self.note = "SAVED. ON NOW".to_owned();
        }
    }

    /// A frame was presented: the keys, mouse clicks, and wheel notches since the last one,
    /// and `Some((then, own_command))` if a restart was requested.
    pub(super) fn frame(&mut self) -> Option<(Then, bool)> {
        self.warmup();
        if let Some(done) = ZIP_DONE.lock().unwrap_or_else(|e| e.into_inner()).take() {
            self.note = done;
            self.changed = true;
        }
        if let Some((new_label, note)) = NV_HEAP_DONE.lock().unwrap_or_else(|e| e.into_inner()).take() {
            if let Some(label) = new_label
                && let Some(nv_row) = ITEMS.iter().position(|item| item.var == NV_HEAP)
            {
                self.values[nv_row] = label;
            }
            self.note = note.chars().take(COLUMNS as usize).collect();
            self.changed = true;
        }
        if let Some(restart) = self.pending_restart.take() {
            return Some(restart);
        }
        let (mut pressed, generation) = {
            let mut keys = MENU_KEYS.lock().unwrap_or_else(|e| e.into_inner());
            (std::mem::take(&mut *keys), PAD_GENERATION.load(Ordering::Relaxed))
        };
        if share::releasing() {
            let toggles = pressed.iter().filter(|key| matches!(key, MenuKey::Pad(VK_F1))).count();
            PAD_TOGGLES.fetch_sub(toggles, Ordering::Release);
            let _ = crate::take_settings_menu_pointer();
            let _ = crate::take_settings_menu_wheel_notches();
            return None;
        }
        if Self::open() {
            let pointer_events = crate::take_settings_menu_pointer();
            if !pointer_events.is_empty()
                && !self.binds.as_ref().is_some_and(|b| b.waiting.is_some())
                && let Some(layout) = self.last_layout
            {
                for ev in pointer_events {
                    self.handle_pointer(layout, ev, &mut pressed);
                }
            }
        } else {
            let _ = crate::take_settings_menu_pointer();
        }
        if pressed.is_empty() {
            if Self::open() {
                let notches = crate::take_settings_menu_wheel_notches();
                if notches != 0 && !self.binds.as_ref().is_some_and(|b| b.waiting.is_some()) {
                    let dir = if notches > 0 { -1 } else { 1 };
                    for _ in 0..notches.unsigned_abs().min(64) {
                        if self.picking {
                            let n = self.imports.len() + 1;
                            let avail = if self.imports.is_empty() { ROWS.saturating_sub(1) } else { ROWS };
                            (self.import_at, self.import_scroll) =
                                scroll_wheel(self.import_at, self.import_scroll, n, avail, dir);
                        } else if let Some(b) = self.binds.as_mut() {
                            let n = binds::ROWS.len() + 1;
                            (b.at, self.binds_scroll) =
                                scroll_wheel(b.at, self.binds_scroll, n, ROWS, dir);
                        } else {
                            let rows = self.rows();
                            let pos = rows.iter().position(|r| *r == self.at).unwrap_or(0);
                            let (next_pos, next_scroll) = scroll_wheel(pos, self.scroll, rows.len(), ROWS, dir);
                            self.at = rows[next_pos];
                            self.scroll = next_scroll;
                        }
                    }
                    self.changed = true;
                }
            }
            self.hear_binding();
            return None;
        }
        let toggles = pressed.iter().filter(|key| matches!(key, MenuKey::Pad(VK_F1))).count();
        for event in pressed {
            let vk = match event {
                MenuKey::Keyboard(vk) => vk,
                MenuKey::Pad(vk) if focused() && generation == PAD_GENERATION.load(Ordering::Acquire) => vk,
                MenuKey::Pad(_) => continue,
            };
            let open = Self::open();
            if open && vk == VK_ESCAPE && let Some(b) = self.binds.as_mut() {
                if b.waiting.take().is_none() {
                    self.binds = None;
                }
                self.note.clear();
                self.changed = true;
                continue;
            }
            if open && self.picking && vk == VK_ESCAPE {
                self.picking = false;
                self.note.clear();
                self.changed = true;
                continue;
            }
            if vk == VK_F1 || (open && vk == VK_ESCAPE) {
                crate::SETTINGS_MENU_OPEN.store(!open && vk == VK_F1, Ordering::Relaxed);
                self.note.clear();
                self.picking = false;
                self.binds = None;
                if !open {
                    self.read_imports();
                    if let Some(i) = ITEMS.iter().position(|item| item.var == "VICTORY_VEHICLE_AUTO_CENTER") {
                        self.values[i] = current_auto_center_choice();
                    }
                    if let Some(i) = ITEMS.iter().position(|item| item.var == FIRST_PERSON) {
                        self.values[i] = if crate::firstperson::on() { "1" } else { "" }.to_owned();
                    }
                }
                self.changed = true;
                continue;
            }
            if !open {
                continue;
            }
            let confirmed = [CONFIRM_PRELOAD, CONFIRM_CLEAR, CONFIRM_IMPORT, CONFIRM_NV_HEAP_REAPPLY].contains(&self.note.as_str());
            if confirmed {
                self.note.clear();
            }
            if self.picking {
                let (n, back) = (self.imports.len() + 1, self.import_at >= self.imports.len());
                match vk {
                    VK_UP => {
                        self.import_at = (self.import_at + n - 1) % n;
                        let avail = if self.imports.is_empty() { ROWS.saturating_sub(1) } else { ROWS };
                        self.import_scroll = keep_in_view(self.import_scroll, self.import_at, n, avail);
                    }
                    VK_DOWN => {
                        self.import_at = (self.import_at + 1) % n;
                        let avail = if self.imports.is_empty() { ROWS.saturating_sub(1) } else { ROWS };
                        self.import_scroll = keep_in_view(self.import_scroll, self.import_at, n, avail);
                    }
                    VK_RETURN if back => self.picking = false,
                    VK_RETURN if !confirmed => self.note = CONFIRM_IMPORT.to_owned(),
                    VK_RETURN => self.import_save(),
                    _ => {}
                }
                self.changed = true;
                if self.pending_restart.is_some() {
                    break;
                }
                continue;
            }
            if let Some(b) = self.binds.as_mut() {
                let n = binds::ROWS.len() + 1;
                let sensitivity = binds::ROWS.get(b.at).is_some_and(|(name, _)| *name == binds::SENSITIVITY);
                if b.waiting.is_none() {
                    match vk {
                        VK_UP => {
                            b.at = (b.at + n - 1) % n;
                            self.binds_scroll = keep_in_view(self.binds_scroll, b.at, n, ROWS);
                        }
                        VK_DOWN => {
                            b.at = (b.at + 1) % n;
                            self.binds_scroll = keep_in_view(self.binds_scroll, b.at, n, ROWS);
                        }
                        VK_RETURN if b.at == binds::ROWS.len() => self.binds = None,
                        VK_LEFT | VK_RIGHT if sensitivity => {
                            self.note = match b.sensitivity(if vk == VK_LEFT { -1 } else { 1 }) {
                                Some(v) => format!("MOUSE SENSITIVITY: {v}"),
                                None => "COULD NOT SAVE BINDINGS.INI".to_owned(),
                            };
                        }
                        VK_RETURN if !sensitivity => {
                            let label = binds::ROWS[b.at].1;
                            b.listen();
                            self.note = format!("PRESS A KEY OR MOUSE BUTTON: {label}").chars().take(COLUMNS as usize).collect();
                        }
                        _ => {}
                    }
                }
                self.changed = true;
                continue;
            }
            match vk {
                VK_TAB => {
                    // SAFETY: plain virtual-key query for Shift+Tab backward cycling.
                    let shift = unsafe { GetAsyncKeyState(i32::from(VK_SHIFT)) } < 0;
                    self.set_tab(self.tab.step(if shift { -1 } else { 1 }));
                }
                VK_UP => {
                    self.at = self.step(-1);
                    let rows = self.rows();
                    let pos = rows.iter().position(|r| *r == self.at).unwrap_or(0);
                    self.scroll = keep_in_view(self.scroll, pos, rows.len(), ROWS);
                }
                VK_DOWN => {
                    self.at = self.step(1);
                    let rows = self.rows();
                    let pos = rows.iter().position(|r| *r == self.at).unwrap_or(0);
                    self.scroll = keep_in_view(self.scroll, pos, rows.len(), ROWS);
                }
                VK_LEFT if self.at < ITEMS.len() => self.change_and_save(self.at, -1),
                VK_RIGHT if self.at < ITEMS.len() => self.change_and_save(self.at, 1),
                VK_RETURN if ITEMS.get(self.at).is_some_and(|i| i.var == BINDS) => match binds::Binds::open() {
                    Some(b) => {
                        self.binds = Some(b);
                        self.binds_scroll = 0;
                        self.note.clear();
                    }
                    None => BINDS_OFF.clone_into(&mut self.note),
                },
                VK_RETURN if ITEMS.get(self.at).is_some_and(|i| i.var == NV_HEAP) => self.apply_nv_heap(confirmed),
                VK_RETURN if self.at < ITEMS.len() => self.change_and_save(self.at, 1),
                VK_RETURN => match self.at - ITEMS.len() {
                    SAVE_RESTART => {
                        if self.save() {
                            self.restart(Then::Play);
                        }
                    }
                    SAVE_NEXT => {
                        self.save();
                    }
                    SAVE_QUIT => {
                        if self.save() {
                            tracing::info!("settings menu: saved, closing the game");
                            #[cfg(windows)]
                            crate::pipeline::save_pipeline_cache();
                            #[cfg(windows)]
                            // SAFETY: this is the current process and save & quit was requested.
                            unsafe {
                                use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
                                TerminateProcess(GetCurrentProcess(), 0);
                            }
                            std::process::exit(0);
                        }
                    }
                    PRELOAD if !confirmed => self.note = CONFIRM_PRELOAD.to_owned(),
                    PRELOAD => {
                        if self.save() {
                            self.restart(Then::Preload);
                        }
                    }
                    CLEAR if !confirmed => self.note = CONFIRM_CLEAR.to_owned(),
                    CLEAR => {
                        if self.save() {
                            self.restart(Then::ClearShaders);
                        }
                    }
                    RESET => self.reset(),
                    EXPORT => self.export_save(),
                    EXPORT_SETTINGS | IMPORT_SETTINGS => {
                        self.share_settings(self.at - ITEMS.len() == EXPORT_SETTINGS);
                        self.changed = true;
                        break;
                    }
                    LOGS => self.zip_logs(),
                    IMPORT => {
                        self.read_imports();
                        self.import_at = 0;
                        self.import_scroll = 0;
                        self.picking = true;
                    }
                    _ => crate::SETTINGS_MENU_OPEN.store(false, Ordering::Relaxed),
                },
                _ => {}
            }
            self.changed = true;
            if self.pending_restart.is_some() {
                break;
            }
        }
        if toggles != 0 {
            PAD_TOGGLES.fetch_sub(toggles, Ordering::Release);
        }
        self.hear_binding();
        self.pending_restart.take()
    }

    fn handle_pointer(&mut self, layout: MenuLayout, ev: crate::MenuPointerEvent, pressed: &mut Vec<MenuKey>) {
        use crate::MenuPointerKind;
        let on_close = hit_test_close(layout, ev);
        if self.hover_close != on_close {
            self.hover_close = on_close;
            self.changed = true;
        }
        if on_close && ev.kind == MenuPointerKind::LeftDown {
            pressed.push(MenuKey::Keyboard(VK_ESCAPE));
            return;
        }
        if self.picking {
            if self.hover_tab.take().is_some() {
                self.changed = true;
            }
            let empty = self.imports.is_empty();
            let avail = if empty { ROWS.saturating_sub(1) } else { ROWS };
            let total = self.imports.len() + 1;
            let first = keep_in_view(self.import_scroll, self.import_at, total, avail);
            let visible = (total - first).min(avail);
            if ev.kind == MenuPointerKind::RightDown {
                pressed.push(MenuKey::Keyboard(VK_ESCAPE));
                return;
            }
            if let Some(slot) = hit_test_row(layout, ev, usize::from(empty), visible) {
                let target = first + slot;
                if self.import_at != target {
                    self.import_at = target;
                    self.changed = true;
                }
                if ev.kind == MenuPointerKind::LeftDown {
                    pressed.push(MenuKey::Keyboard(VK_RETURN));
                }
            }
            return;
        }
        if let Some(b) = self.binds.as_mut() {
            if self.hover_tab.take().is_some() {
                self.changed = true;
            }
            let total = binds::ROWS.len() + 1;
            let first = keep_in_view(self.binds_scroll, b.at, total, ROWS);
            let visible = (total - first).min(ROWS);
            if let Some(slot) = hit_test_row(layout, ev, 0, visible) {
                let target = first + slot;
                if b.at != target {
                    b.at = target;
                    self.changed = true;
                }
                let is_sens = binds::ROWS.get(target).is_some_and(|(name, _)| *name == binds::SENSITIVITY);
                match ev.kind {
                    MenuPointerKind::Move => {}
                    MenuPointerKind::LeftDown => {
                        let key = if is_sens {
                            if hit_test_stepper(layout, ev) == Some(-1) { VK_LEFT } else { VK_RIGHT }
                        } else {
                            VK_RETURN
                        };
                        pressed.push(MenuKey::Keyboard(key));
                    }
                    MenuPointerKind::RightDown => {
                        pressed.push(MenuKey::Keyboard(if is_sens { VK_LEFT } else { VK_ESCAPE }));
                    }
                }
            } else if ev.kind == MenuPointerKind::RightDown {
                pressed.push(MenuKey::Keyboard(VK_ESCAPE));
            }
            return;
        }
        let on_tab = hit_test_tab(layout, ev);
        if self.hover_tab != on_tab {
            self.hover_tab = on_tab;
            self.changed = true;
        }
        if let Some(tab) = on_tab {
            if ev.kind == MenuPointerKind::LeftDown {
                self.set_tab(tab);
            }
            return;
        }
        let rows = self.rows();
        let total = rows.len();
        let pos = rows.iter().position(|r| *r == self.at).unwrap_or(0);
        let first = keep_in_view(self.scroll, pos, total, ROWS);
        let visible = (total - first).min(ROWS);
        if let Some(slot) = hit_test_row(layout, ev, 0, visible) {
            let target_row = rows[first + slot];
            if self.at != target_row {
                self.at = target_row;
                self.changed = true;
            }
            let cyclable = ITEMS.get(target_row).is_some_and(|i| i.var != NV_HEAP && i.var != BINDS);
            match ev.kind {
                MenuPointerKind::Move => {}
                MenuPointerKind::LeftDown => {
                    if cyclable && hit_test_stepper(layout, ev) == Some(-1) {
                        pressed.push(MenuKey::Keyboard(VK_LEFT));
                    } else {
                        pressed.push(MenuKey::Keyboard(VK_RETURN));
                    }
                }
                MenuPointerKind::RightDown if target_row < ITEMS.len() => {
                    pressed.push(MenuKey::Keyboard(VK_LEFT));
                }
                MenuPointerKind::RightDown => {}
            }
        }
    }

    pub(super) fn draw(&mut self, host: &Host, list: &HostList, back: &ID3D12Resource, (width, height): (u32, u32), format: DXGI_FORMAT) {
        if self.failed {
            return;
        }
        let open = Self::open();
        let line = if open { None } else { fps_line() };
        if !open && line.is_none() {
            return;
        }
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();
        let pct = scale_pct(height);
        if self.buffers.as_ref().is_none_or(|b| (b.format, b.pct) != (format, pct)) {
            if let Some(old) = self.buffers.take() {
                crate::host::retire(old);
            }
            self.buffers = Buffers::new(host, format, pct);
            self.failed = self.buffers.is_none();
            self.changed = true;
        }
        if self.painted != line {
            self.painted = line.clone();
            self.changed = true;
        }
        let Some((bw, bh, bpitch)) = self.buffers.as_ref().map(|b| (b.width, b.height, b.pitch as usize)) else { return };
        let pic = if self.changed {
            self.changed = false;
            match &line {
                Some(l) => Self::render_pill(l, bw, bh, pct, format, bpitch),
                None => self.render_menu(bw, bh, pct, format, bpitch),
            }
        } else {
            None
        };
        let Some(buffers) = &mut self.buffers else { return };
        if let Some(p) = pic {
            buffers.upload(p);
        }
        let (w, h) = match &line {
            Some(l) => pill_size_for(l, pct),
            None => (buffers.width, buffers.height),
        };
        let (w, h) = (w.min(width), h.min(height));
        let margin = s(10, pct);
        let (x, y) = if line.is_some() {
            self.last_layout = None;
            (hud_x(hud_right().load(Ordering::Relaxed), w, width, margin), margin.min(height.saturating_sub(h)))
        } else {
            let dx = (width - w) / 2;
            let dy = (height - h) / 2;
            self.last_layout = Some(MenuLayout {
                frame_w: width,
                frame_h: height,
                dst_x: dx,
                dst_y: dy,
                panel_w: w,
                panel_h: h,
                pct,
            });
            (dx, dy)
        };
        let list = &list.list;
        // SAFETY: open command list and live resources; bounds clamped to `(width, height)`.
        unsafe {
            if std::mem::take(&mut buffers.fresh) {
                if std::mem::replace(&mut buffers.used, true) {
                    crate::barstat::rb(list, &[transition(&buffers.card, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST)]);
                }
                list.CopyResource(&buffers.card, &buffers.uploads[buffers.turn].0);
                crate::barstat::rb(list, &[transition(&buffers.card, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            }
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&buffers.card),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: format,
                            Width: buffers.width,
                            Height: buffers.height,
                            Depth: 1,
                            RowPitch: buffers.pitch,
                        },
                    },
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(back),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let part = D3D12_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
            list.CopyTextureRegion(&to, x, y, 0, &from, Some(&part));
        }
    }
}

mod binds {
    use std::path::PathBuf;
    use std::sync::atomic::Ordering::Release;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

    pub(super) const SENSITIVITY: &str = "Sensitivity";
    pub(super) const ROWS: [(&str, &str); 25] = [
        ("MoveUp", "MOVE FORWARD"),
        ("MoveDown", "MOVE BACK"),
        ("MoveLeft", "MOVE LEFT"),
        ("MoveRight", "MOVE RIGHT"),
        ("Walk", "WALK (HOLD)"),
        ("RT", "RT (SHOOT, ACCELERATE)"),
        ("LT", "LT (AIM, BRAKE)"),
        ("A", "A (CONFIRM)"),
        ("B", "B (BACK)"),
        ("X", "X"),
        ("Y", "Y (CAR IN OR OUT)"),
        ("LB", "LB"),
        ("RB", "RB"),
        ("LS", "LEFT STICK CLICK"),
        ("RS", "RIGHT STICK CLICK"),
        ("VehicleHorn", "VEHICLE HORN (DRIVER)"),
        ("VehicleRadio", "VEHICLE RADIO (DRIVER)"),
        ("VehicleHeadlights", "VEHICLE HEADLIGHTS (DRIVER)"),
        ("Menu", "MENU"),
        ("View", "VIEW"),
        ("DpadUp", "D-PAD UP"),
        ("DpadDown", "D-PAD DOWN"),
        ("DpadLeft", "D-PAD LEFT"),
        ("DpadRight", "D-PAD RIGHT"),
        (SENSITIVITY, "MOUSE SENSITIVITY"),
    ];

    pub(super) struct Binds {
        file: PathBuf,
        text: String,
        pub(super) at: usize,
        pub(super) waiting: Option<[bool; 256]>,
    }

    impl Binds {
        pub(super) fn open() -> Option<Binds> {
            let file = PathBuf::from(std::env::var_os("VICTORY_MNK_BINDINGS")?);
            let text = super::read_text_lossy(&file)?;
            Some(Binds { file, text, at: 0, waiting: None })
        }

        pub(super) fn profile() -> Option<Self> {
            Self::open().or_else(|| {
                let file = super::settings_file()?.with_file_name("bindings.ini");
                let text = super::read_text_lossy(&file)?;
                Some(Self { file, text, at: 0, waiting: None })
            })
        }

        pub(super) fn saved_value(&self, name: &str) -> Option<String> {
            self.text.lines().rev().find_map(|line| setting(line, name)).map(|v| v.trim().to_ascii_uppercase())
        }

        pub(super) fn value(&self, name: &str) -> String {
            self.saved_value(name).unwrap_or_default()
        }

        pub(super) fn import(&mut self, bindings: &std::collections::BTreeMap<&str, String>) -> bool {
            let mut text = self.text.clone();
            for (&name, value) in bindings {
                text = with(&text, name, value);
            }
            if super::share::store(&self.file, &text).is_err() {
                return false;
            }
            self.text = text;
            crate::MNK_BINDINGS_CHANGED.fetch_add(1, Release);
            true
        }

        pub(super) fn set(&mut self, name: &str, value: &str) -> bool {
            let text = with(&self.text, name, value);
            let written = std::fs::write(&self.file, &text).is_ok();
            if written {
                self.text = text;
                crate::MNK_BINDINGS_CHANGED.fetch_add(1, Release);
            }
            written
        }

        pub(super) fn sensitivity(&mut self, step: isize) -> Option<String> {
            let now = self.value(SENSITIVITY).parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.135);
            let next = format!("{:.3}", (now + 0.015 * step as f32).clamp(0.015, 1.5));
            self.set(SENSITIVITY, &next).then_some(next)
        }

        pub(super) fn listen(&mut self) {
            self.waiting = Some(held());
        }

        pub(super) fn heard(&mut self) -> Option<u8> {
            let was = self.waiting.as_mut()?;
            let now = held();
            let key = (1..255).find(|&vk| now[vk] && !was[vk] && !matches!(vk, 0x1B | 0x70)).map(|vk| vk as u8);
            *was = now;
            if key.is_some() {
                self.waiting = None;
            }
            key
        }
    }

    fn held() -> [bool; 256] {
        let mut down = [false; 256];
        for (vk, d) in down.iter_mut().enumerate().skip(1).take(254) {
            // SAFETY: plain virtual-key query.
            *d = unsafe { GetAsyncKeyState(vk as i32) } < 0;
        }
        down
    }

    fn setting<'a>(line: &'a str, name: &str) -> Option<&'a str> {
        let (k, v) = line.split(['#', ';']).next()?.split_once('=')?;
        k.trim().eq_ignore_ascii_case(name).then_some(v)
    }

    fn with(text: &str, name: &str, value: &str) -> String {
        let end = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let mut out: Vec<String> = Vec::new();
        let mut done = false;
        for line in text.lines() {
            if setting(line, name).is_some() {
                if !done {
                    out.push(format!("{name} = {value}"));
                    done = true;
                }
                continue;
            }
            out.push(line.to_owned());
        }
        if !done {
            out.push(format!("{name} = {value}"));
        }
        out.join(end) + end
    }

    pub(super) fn name(vk: u8) -> String {
        match vk {
            0x2E => String::new(),
            b'A'..=b'Z' | b'0'..=b'9' => (vk as char).to_string(),
            1 => "Mouse1".into(),
            2 => "Mouse2".into(),
            4 => "Mouse3".into(),
            5 => "Mouse4".into(),
            6 => "Mouse5".into(),
            8 => "Backspace".into(),
            9 => "Tab".into(),
            13 => "Enter".into(),
            16 => "Shift".into(),
            17 => "Ctrl".into(),
            18 => "Alt".into(),
            20 => "CapsLock".into(),
            32 => "Space".into(),
            33 => "PageUp".into(),
            34 => "PageDown".into(),
            35 => "End".into(),
            36 => "Home".into(),
            37 => "Left".into(),
            38 => "Up".into(),
            39 => "Right".into(),
            40 => "Down".into(),
            45 => "Insert".into(),
            0x60..=0x69 => format!("Num{}", vk - 0x60),
            0x71..=0x7B => format!("F{}", vk - 0x6F),
            0xA0 => "LShift".into(),
            0xA1 => "RShift".into(),
            0xA2 => "LCtrl".into(),
            0xA3 => "RCtrl".into(),
            0xA4 => "LAlt".into(),
            0xA5 => "RAlt".into(),
            0xBA => ";".into(),
            0xBB => "=".into(),
            0xBC => ",".into(),
            0xBD => "-".into(),
            0xBE => ".".into(),
            0xBF => "/".into(),
            0xC0 => "`".into(),
            0xDB => "[".into(),
            0xDC => "\\".into(),
            0xDD => "]".into(),
            0xDE => "'".into(),
            _ => format!("0x{vk:02X}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialises menu tests that mutate process-wide environment variables.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn settings_test_menu() -> Menu {
        settings_test_menu_for(crate::streamline::GpuCaps::unrestricted())
    }

    fn settings_test_menu_for(caps: crate::streamline::GpuCaps) -> Menu {
        let started = vec![String::new(); ITEMS.len()];
        let values = started.clone();
        Menu {
            started,
            values,
            caps,
            tab: MenuTab::All,
            hover_tab: None,
            hover_close: false,
            at: 0,
            scroll: 0,
            note: String::new(),
            changed: true,
            painted: None,
            buffers: None,
            failed: false,
            imports: Vec::new(),
            import_at: 0,
            import_scroll: 0,
            picking: false,
            pending_restart: None,
            binds: None,
            binds_scroll: 0,
            last_layout: None,
        }
    }

    #[test]
    fn series_s_resolution_row_follows_the_selected_output() {
        let item = ITEMS.iter().find(|i| i.var == S_RES).unwrap();
        for (picture, size, mode, pc_fsr, sdk, expected) in [
            ("", "540", "performance", false, true, "960X540"),
            ("1440", "720", "quality", false, true, "QUALITY (1280X720)"),
            ("1440", "626", "balanced", false, true, "BALANCED (1280X720)"),
            ("1440", "540", "performance", false, true, "PERFORMANCE (1280X720)"),
            ("1440", "360", "ultraperformance", false, true, "ULTRA PERFORMANCE (853X480)"),
            ("4k", "360", "ultraperformance", false, true, "ULTRA PERFORMANCE (1280X720)"),
            ("4k", "720", "quality", false, true, "QUALITY (1280X720)"),
            ("4k", "720", "off", false, true, "1280X720 (THE GAME)"),
            ("4k", "360", "ultraperformance", false, false, "ULTRA PERFORMANCE"),
            ("4k", "540", "performance", true, true, "PERFORMANCE"),
            ("4k", "720", "off", true, false, "QUALITY"),
            ("4k", "custom", "quality", false, true, "CUSTOM"),
        ] {
            let shown = large_series_s_resolution(size, picture, mode, pc_fsr, sdk)
                .unwrap_or_else(|| shown_value(item, size));
            assert_eq!(shown, expected, "{picture} / {size} / {pc_fsr} / {sdk}");
        }
    }

    #[test]
    fn reset_settings_reports_errors_and_accepts_missing_file() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved_lift = std::env::var_os("VICTORY_SHADOW_LIFT");
        let saved_exposure = std::env::var_os("VICTORY_EXPOSURE");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("victory-settings.txt");
        let mut menu = settings_test_menu();
        menu.reset_at(&file);
        assert_eq!(menu.note, "RESET. PLAY DEFAULTS AT THE NEXT START");

        std::fs::write(&file, "VICTORY_MENU_DLSS=off\r\n").unwrap();
        menu.reset_at(&file);
        assert!(!file.exists());
        assert_eq!(menu.note, "RESET. PLAY DEFAULTS AT THE NEXT START");

        std::fs::create_dir(&file).unwrap();
        menu.reset_at(&file);
        assert_eq!(menu.note, "COULD NOT RESET THE SETTINGS FILE");
        assert!(file.is_dir());
        // SAFETY: serialised by `ENV_LOCK`; restore the variables `apply_live` touched.
        unsafe {
            match saved_lift {
                Some(v) => std::env::set_var("VICTORY_SHADOW_LIFT", v),
                None => std::env::remove_var("VICTORY_SHADOW_LIFT"),
            }
            match saved_exposure {
                Some(v) => std::env::set_var("VICTORY_EXPOSURE", v),
                None => std::env::remove_var("VICTORY_EXPOSURE"),
            }
        }
    }

    #[test]
    fn gray_shadow_lift_is_live_and_saved_as_a_percentage() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        struct Restore(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                for (var, value) in &self.0 {
                    // SAFETY: serialised by `ENV_LOCK`.
                    unsafe {
                        match value {
                            Some(v) => std::env::set_var(var, v),
                            None => std::env::remove_var(var),
                        }
                    }
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("victory-settings.txt");
        let _restore = Restore(vec![
            ("VICTORY_SHADOW_LIFT", std::env::var_os("VICTORY_SHADOW_LIFT")),
            ("VICTORY_MENU_FILE", std::env::var_os("VICTORY_MENU_FILE")),
        ]);
        // SAFETY: serialised by `ENV_LOCK`.
        unsafe {
            std::env::remove_var("VICTORY_SHADOW_LIFT");
            std::env::set_var("VICTORY_MENU_FILE", &file);
        }
        let row = ITEMS.iter().position(|i| i.var == "VICTORY_SHADOW_LIFT").unwrap();
        let values: Vec<String> = ITEMS.iter().map(|i| get(i.var)).collect();
        let mut menu = Menu {
            started: values.clone(),
            values,
            caps: crate::streamline::GpuCaps::unrestricted(),
            tab: MenuTab::All,
            hover_tab: None,
            hover_close: false,
            at: row,
            scroll: 0,
            note: String::new(),
            changed: true,
            painted: None,
            buffers: None,
            failed: false,
            imports: Vec::new(),
            import_at: 0,
            import_scroll: 0,
            picking: false,
            pending_restart: None,
            binds: None,
            binds_scroll: 0,
            last_layout: None,
        };
        assert_eq!(shown_value(&ITEMS[row], ""), "0% (OFF)");
        assert!(live(&ITEMS[row]));
        for percent in 1..=10 {
            menu.change_and_save(row, 1);
            assert_eq!(shown_value(&ITEMS[row], &menu.values[row]), format!("{}%", percent * 10).replace("100%", "100% (MAX)"));
        }
        assert_eq!(std::env::var("VICTORY_SHADOW_LIFT").as_deref(), Ok("0.3"));
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(saved.contains("VICTORY_SHADOW_LIFT=0.3"), "{saved}");
    }

    #[test]
    fn restart_script_uses_wait_process_and_utf16le_base64() {
        assert_eq!(encode_powershell_command("A"), "QQA=");
        assert_eq!(
            sanitize_ps_args("play 'C:\\My $Game\\game''s.exe' --series-s --res '1440'"),
            "'play' 'C:\\My $Game\\game''s.exe' --series-s --res '1440'"
        );
        assert_eq!(
            sanitize_ps_args("-Exe 'C:\\game.exe' -Build release -FrameGenReady"),
            "-Exe 'C:\\game.exe' -Build 'release' -FrameGenReady"
        );
        // Shell metacharacters are single-quoted verbatim rather than executed.
        assert_eq!(
            sanitize_ps_args("play; Start-Process calc.exe | $(whoami)"),
            "'play;' 'Start-Process' 'calc.exe' '|' '$(whoami)'"
        );
        let script = build_restart_script("C:\\My $Dir\\victory's.exe", "play 'C:\\g.exe' --fps 60", 4242, Then::Preload);
        assert!(script.starts_with("Wait-Process -Id 4242 -ErrorAction SilentlyContinue; "));
        assert!(script.contains("$env:VICTORY_PRELOAD='1'; "));
        assert!(script.contains("& 'C:\\My $Dir\\victory''s.exe' 'play' 'C:\\g.exe' --fps '60'"));
        let encoded = encode_powershell_command(&script);
        assert!(encoded.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')));
    }

    #[test]
    fn reset_restores_defaults_and_live_toggles() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved_lift = std::env::var_os("VICTORY_SHADOW_LIFT");
        let saved_exposure = std::env::var_os("VICTORY_EXPOSURE");
        let started: Vec<String> = ITEMS.iter().map(|i| i.values.last().unwrap().0.to_owned()).collect();
        let mut menu = Menu {
            values: started.clone(),
            started,
            caps: crate::streamline::GpuCaps::unrestricted(),
            tab: MenuTab::All,
            hover_tab: None,
            hover_close: false,
            at: 0,
            scroll: 0,
            note: String::new(),
            changed: false,
            painted: None,
            buffers: None,
            failed: false,
            imports: Vec::new(),
            import_at: 0,
            import_scroll: 0,
            picking: false,
            pending_restart: None,
            binds: None,
            binds_scroll: 0,
            last_layout: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("victory-settings.txt");
        std::fs::write(&file, "VICTORY_MENU_DLSS=off\r\n").unwrap();
        fps_line_on().store(false, Ordering::Relaxed);
        super::super::panel::shown().store(true, Ordering::Relaxed);
        menu.reset_at(&file);
        assert!(!file.exists());
        let defaults: Vec<String> = ITEMS.iter().map(|i| default_value(i).to_owned()).collect();
        assert_eq!(menu.values, defaults);
        assert_eq!(menu.started, defaults);
        assert_eq!(menu.value("VICTORY_EXPOSURE"), "0", "exposure resets to 0 (OFF), not -1 EV");
        assert!(fps_line_on().load(Ordering::Relaxed));
        assert!(!super::super::panel::shown().load(Ordering::Relaxed));
        assert_eq!(menu.note, "RESET. PLAY DEFAULTS AT THE NEXT START");
        // SAFETY: serialised by `ENV_LOCK`; restore the variables `apply_live` touched.
        unsafe {
            match saved_lift {
                Some(v) => std::env::set_var("VICTORY_SHADOW_LIFT", v),
                None => std::env::remove_var("VICTORY_SHADOW_LIFT"),
            }
            match saved_exposure {
                Some(v) => std::env::set_var("VICTORY_EXPOSURE", v),
                None => std::env::remove_var("VICTORY_EXPOSURE"),
            }
        }
    }

    #[test]
    fn menu_greys_out_and_clamps_options_by_gpu_tier() {
        use crate::streamline::GpuCaps;

        // AMD RX 9000: DLSS greyed out, FSR enabled with all 5 modes + Off, FG Type toggles strictly FSR 3 / FSR 4 (default FSR 4), max 2x.
        let mut rx9000 = settings_test_menu_for(GpuCaps::from_adapter(Some(0x1002), "AMD Radeon RX 9070 XT"));
        rx9000.values[Menu::item_idx(DLSS).unwrap()] = "quality".to_owned();
        rx9000.values[Menu::item_idx(FSR).unwrap()] = "quality".to_owned();
        rx9000.values[Menu::item_idx(FRAMEGEN).unwrap()] = "4".to_owned();
        rx9000.clamp_for_caps();
        assert_eq!(rx9000.value(DLSS), "off");
        assert_eq!(rx9000.value(FG_TYPE), "fsr4");
        assert_eq!(rx9000.value(FRAMEGEN), "2");
        assert!(rx9000.disabled_reason(Menu::item_idx(DLSS).unwrap()).is_some());
        assert!(rx9000.disabled_reason(Menu::item_idx(DLSS_PRESET).unwrap()).is_some());
        assert!(rx9000.disabled_reason(Menu::item_idx(FSR).unwrap()).is_none());
        assert!(!rx9000.change(Menu::item_idx(DLSS).unwrap(), 1));
        assert!(rx9000.change(Menu::item_idx(FSR).unwrap(), 1));
        assert_eq!(rx9000.value(FSR), "balanced");
        let fg_type_idx = Menu::item_idx(FG_TYPE).unwrap();
        let mut seen = Vec::new();
        for _ in 0..4 {
            rx9000.change(fg_type_idx, 1);
            seen.push(rx9000.value(FG_TYPE).to_owned());
        }
        assert_eq!(seen, ["mvfg", "ditto", "fsr", "fsr4"]);

        // AMD RX 500: DLSS greyed out, default FG Type MVFG keeps Frame Gen selectable (2x-6x) instead of UNAVAILABLE.
        let mut rx580 = settings_test_menu_for(GpuCaps::from_adapter(Some(0x1002), "AMD Radeon RX 580 Series"));
        let fg_idx = Menu::item_idx(FRAMEGEN).unwrap();
        rx580.values[fg_idx] = "6".to_owned();
        rx580.values[fg_type_idx] = "fsr".to_owned();
        rx580.clamp_for_caps();
        assert_eq!(rx580.value(FG_TYPE), "mvfg");
        assert_eq!(rx580.value(FRAMEGEN), "6");
        assert!(rx580.disabled_reason(fg_idx).is_none());
        assert!(rx580.disabled_reason(fg_type_idx).is_none());

        // NVIDIA RTX 30: defaults to MVFG (2x-6x) so FRAME GENERATION is immediately active (never UNAVAILABLE),
        // and cycles FSR 3 (2x over DLSS) and DittoSR (2x) cleanly.
        let mut rtx30 = settings_test_menu_for(GpuCaps::from_adapter(Some(0x10DE), "NVIDIA GeForce RTX 3080"));
        rtx30.values[fg_idx] = "0".to_owned();
        rtx30.values[fg_type_idx] = "dlss".to_owned();
        rtx30.values[Menu::item_idx(MFG).unwrap()] = "1".to_owned();
        rtx30.clamp_for_caps();
        assert_eq!(rtx30.value(FG_TYPE), "mvfg");
        assert_eq!(rtx30.value(FRAMEGEN), "0");
        assert_eq!(rtx30.value(MFG), "");
        assert!(rtx30.disabled_reason(fg_idx).is_none());
        assert!(rtx30.disabled_reason(fg_type_idx).is_none());
        assert!(rtx30.disabled_reason(Menu::item_idx(MFG).unwrap()).is_some());
        let mut mvfg_mults = Vec::new();
        for _ in 0..6 {
            assert!(rtx30.change(fg_idx, 1));
            mvfg_mults.push(rtx30.value(FRAMEGEN).to_owned());
        }
        assert_eq!(mvfg_mults, ["2", "3", "4", "5", "6", "0"]);
        rtx30.values[fg_idx] = "6".to_owned();
        assert!(rtx30.change(fg_type_idx, 1));
        assert_eq!(rtx30.value(FG_TYPE), "ditto");
        assert_eq!(rtx30.value(FRAMEGEN), "2");
        rtx30.values[fg_idx] = "6".to_owned();
        assert!(rtx30.change(fg_type_idx, 1));
        assert_eq!(rtx30.value(FG_TYPE), "fsr");
        assert_eq!(rtx30.value(FRAMEGEN), "2");

        // NVIDIA RTX 40: defaults to 2x DLSS when MFG Unlocker is off; enabling built-in MFG Unlocker unlocks 2x-6x DLSS FG!
        let mut rtx40 = settings_test_menu_for(GpuCaps::from_adapter(Some(0x10DE), "NVIDIA GeForce RTX 4080"));
        rtx40.values[fg_type_idx] = "fsr".to_owned();
        rtx40.values[fg_idx] = "4".to_owned();
        rtx40.values[Menu::item_idx(FORCE_MFG).unwrap()] = "1".to_owned();
        rtx40.clamp_for_caps();
        assert_eq!(rtx40.value(FG_TYPE), "dlss");
        assert_eq!(rtx40.value(FRAMEGEN), "2");
        assert_eq!(rtx40.value(FORCE_MFG), "");
        assert!(rtx40.disabled_reason(fg_type_idx).is_none());
        assert!(rtx40.disabled_reason(Menu::item_idx(MFG).unwrap()).is_none());
        assert!(rtx40.disabled_reason(Menu::item_idx(FORCE_MFG).unwrap()).is_some());
        assert!(rtx40.change(Menu::item_idx(MFG).unwrap(), 1));
        assert_eq!(rtx40.value(MFG), "1");
        rtx40.values[fg_idx] = "0".to_owned();
        let mut rtx40_mults = Vec::new();
        for _ in 0..6 {
            assert!(rtx40.change(fg_idx, 1));
            rtx40_mults.push(rtx40.value(FRAMEGEN).to_owned());
        }
        assert_eq!(rtx40_mults, ["2", "3", "4", "5", "6", "0"]);

        // NVIDIA RTX 50: FSR greyed out, DLSS active, defaults to DLSS cycling 0, 2, 3, 4, 5, 6.
        let mut rtx50 = settings_test_menu_for(GpuCaps::from_adapter(Some(0x10DE), "NVIDIA GeForce RTX 5070 Ti"));
        rtx50.values[Menu::item_idx(FSR).unwrap()] = "quality".to_owned();
        rtx50.values[fg_type_idx] = "fsr4".to_owned();
        rtx50.clamp_for_caps();
        assert_eq!(rtx50.value(FSR), "off");
        assert_eq!(rtx50.value(FG_TYPE), "dlss");
        assert!(rtx50.disabled_reason(Menu::item_idx(FSR).unwrap()).is_some());
        assert!(rtx50.disabled_reason(Menu::item_idx(DLSS).unwrap()).is_none());
        assert!(rtx50.disabled_reason(fg_type_idx).is_none());
        rtx50.values[fg_idx] = "0".to_owned();
        let mut mults = Vec::new();
        for _ in 0..6 {
            assert!(rtx50.change(fg_idx, 1));
            mults.push(rtx50.value(FRAMEGEN).to_owned());
        }
        assert_eq!(mults, ["2", "3", "4", "5", "6", "0"]);
    }

    #[test]
    fn sharpen_amount_and_sharpener_apply_live_and_save() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved_amount = std::env::var_os(SHARPEN);
        let saved_filter = std::env::var_os(SHARPENER);
        let saved_file = std::env::var_os("VICTORY_MENU_FILE");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("victory-settings.txt");
        // SAFETY: serialised by `ENV_LOCK`.
        unsafe {
            std::env::remove_var(SHARPEN);
            std::env::remove_var(SHARPENER);
            std::env::set_var("VICTORY_MENU_FILE", &file);
        }
        let mut menu = settings_test_menu_for(crate::streamline::GpuCaps::unrestricted());
        let amount_row = Menu::item_idx(SHARPEN).unwrap();
        let filter_row = Menu::item_idx(SHARPENER).unwrap();
        assert!(live(&ITEMS[amount_row]) && live(&ITEMS[filter_row]));
        menu.change_and_save(amount_row, 1);
        assert_eq!(menu.values[amount_row], "0.05");
        assert_eq!(crate::sharpen::strength(), 0.05);
        menu.change_and_save(amount_row, -2);
        assert_eq!(menu.values[amount_row], "2");
        assert_eq!(crate::sharpen::strength(), 2.0);
        menu.change_and_save(filter_row, 1);
        assert_eq!(menu.values[filter_row], "cas");
        assert!(crate::sharpen::sharpener());
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(saved.contains("VICTORY_SHARPEN=2") && saved.contains("VICTORY_SHARPENER=cas"), "{saved}");
        // SAFETY: serialised by `ENV_LOCK`.
        unsafe {
            match saved_amount { Some(v) => std::env::set_var(SHARPEN, v), None => std::env::remove_var(SHARPEN) }
            match saved_filter { Some(v) => std::env::set_var(SHARPENER, v), None => std::env::remove_var(SHARPENER) }
            match saved_file { Some(v) => std::env::set_var("VICTORY_MENU_FILE", v), None => std::env::remove_var("VICTORY_MENU_FILE") }
        }
        crate::sharpen::set("0");
        crate::sharpen::set_sharpener("");
    }

    #[test]
    fn series_s_picture_size_hides_on_series_x_and_warns_at_4k() {
        let mut menu = settings_test_menu_for(crate::streamline::GpuCaps::unrestricted());
        let console = Menu::item_idx(CONSOLE).unwrap();
        let out = Menu::item_idx(S_OUT).unwrap();
        "series-x".clone_into(&mut menu.values[console]);
        assert!(!menu.rows().contains(&out));
        "series-s".clone_into(&mut menu.values[console]);
        assert!(menu.rows().contains(&out));
        "1440".clone_into(&mut menu.values[out]);
        menu.change(out, 1);
        assert_eq!((menu.values[out].as_str(), menu.note.as_str()), ("4k", S_OUT_4K_NOTE));
        menu.change(out, 1);
        assert!(menu.note.is_empty());
    }

    #[test]
    fn exposure_is_live_defaults_to_zero_and_resets_to_zero() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved_exp = std::env::var_os("VICTORY_EXPOSURE");
        let saved_lift = std::env::var_os("VICTORY_SHADOW_LIFT");
        let saved_file = std::env::var_os("VICTORY_MENU_FILE");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("victory-settings.txt");
        // SAFETY: serialised by `ENV_LOCK`.
        unsafe {
            std::env::remove_var("VICTORY_EXPOSURE");
            std::env::set_var("VICTORY_MENU_FILE", &file);
        }
        let row = Menu::item_idx("VICTORY_EXPOSURE").unwrap();
        assert!(live(&ITEMS[row]));
        assert_eq!(shown_value(&ITEMS[row], ""), "0 (OFF)");
        assert_eq!(default_value(&ITEMS[row]), "0");
        let mut menu = settings_test_menu();
        menu.change_and_save(row, 1);
        assert_eq!(menu.values[row], "0.5");
        assert_eq!(std::env::var("VICTORY_EXPOSURE").as_deref(), Ok("0.5"));
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(saved.contains("VICTORY_EXPOSURE=0.5"), "{saved}");
        menu.reset_at(&file);
        assert_eq!(menu.values[row], "0");
        assert_eq!(std::env::var("VICTORY_EXPOSURE").as_deref(), Ok("0"));
        // SAFETY: serialised by `ENV_LOCK`.
        unsafe {
            match saved_exp { Some(v) => std::env::set_var("VICTORY_EXPOSURE", v), None => std::env::remove_var("VICTORY_EXPOSURE") }
            match saved_lift { Some(v) => std::env::set_var("VICTORY_SHADOW_LIFT", v), None => std::env::remove_var("VICTORY_SHADOW_LIFT") }
            match saved_file { Some(v) => std::env::set_var("VICTORY_MENU_FILE", v), None => std::env::remove_var("VICTORY_MENU_FILE") }
        }
    }

    #[test]
    fn the_zip_note_says_how_it_went() {
        use std::io::{Error, ErrorKind};
        assert_eq!(ACTIONS[LOGS], "ZIP LOGS FOR A BUG REPORT");
        for line in ABOUT_LOGS.iter().chain(&[ZIPPING_LOGS, ZIPPED_LOGS, NO_LOGS_FOUND, "ZIP FAILED: A LOG OR FOLDER IS GONE"]) {
            assert!(line.len() <= COLUMNS as usize, "{line}");
        }
        let ok = Ok((PathBuf::from("a.zip"), vec!["x.log".to_owned()]));
        assert_eq!(zip_note(&ok), (ZIPPED_LOGS.to_owned(), true));
        let empty = Ok((PathBuf::from("a.zip"), Vec::new()));
        assert_eq!(zip_note(&empty), (NO_LOGS_FOUND.to_owned(), false));
        assert_eq!(zip_note(&Err(Error::new(ErrorKind::NotFound, "no logs found"))), (NO_LOGS_FOUND.to_owned(), false));
        for (kind, text) in [
            (ErrorKind::PermissionDenied, "ZIP FAILED: ACCESS DENIED"),
            (ErrorKind::NotFound, "ZIP FAILED: A LOG OR FOLDER IS GONE"),
            (ErrorKind::Other, "ZIP FAILED: SEE THE LOG FILE"),
        ] {
            let (note, show) = zip_note(&Err(Error::new(kind, "x")));
            assert_eq!((note.as_str(), show), (text, false));
            assert!(note.len() <= COLUMNS as usize, "{note}");
        }
    }

    #[test]
    fn ray_tracing_row_shows_running_mode_and_saves_clean_switches() {
        use crate::hwrt::Mode;

        let row = ITEMS.iter().position(|i| i.var == RT).unwrap();
        let item = &ITEMS[row];
        for (choice, running, expected) in [
            ("software", Mode::Hardware, "SOFTWARE (NOW: HARDWARE)"),
            ("software", Mode::Software, "SOFTWARE"),
            ("off", Mode::Hardware, "OFF (NOW: HARDWARE)"),
            ("hardware", Mode::Off, "HARDWARE (NOW: OFF)"),
            ("hardware", Mode::Software, "HARDWARE (NOW: SOFTWARE)"),
            ("hardware", Mode::Hardware, "HARDWARE"),
        ] {
            assert_eq!(shown_rt_value(item, choice, running), expected);
        }
        assert_eq!(rt_choice_from_flags("1", "1"), "hardware");
        assert_eq!(rt_choice_from_flags("", "1"), "software");
        assert_eq!(rt_choice_from_flags("", ""), "off");

        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("victory-menu-rt-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("settings.txt");
        let _ = std::fs::write(&file, "VICTORY_BVH_BUILDER=1\r\nVICTORY_MENU_RT=software\r\n");
        let prev = std::env::var_os("VICTORY_MENU_FILE");
        // SAFETY: serialised by `ENV_LOCK` for this test.
        unsafe { std::env::set_var("VICTORY_MENU_FILE", &file) };

        let mut menu = settings_test_menu();
        menu.started[row] = "software".to_owned();
        menu.values[row] = "hardware".to_owned();
        assert!(menu.save());
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(saved.contains("VICTORY_HW_RT=1\r\n"), "{saved}");
        assert!(saved.contains("VICTORY_BVH_BUILDER=\r\n"), "{saved}");
        assert!(!saved.contains("VICTORY_MENU_RT="), "{saved}");

        // Reset restores VICTORY_LEAVE_OUT default and RT off while preserving NV_HEAP display.
        let nv_row = ITEMS.iter().position(|i| i.var == NV_HEAP).unwrap();
        menu.values[nv_row] = "DEFAULT 512 MB (LOW FOR RT)".to_owned();
        menu.reset_at(&file);
        assert_eq!(menu.value(RT), "off");
        assert_eq!(menu.value("VICTORY_LEAVE_OUT"), "02384a60fda6f2d0,731a39171b568298");
        assert_eq!(menu.value(NV_HEAP), "DEFAULT 512 MB (LOW FOR RT)");

        // SAFETY: serialised by `ENV_LOCK` for this test.
        unsafe {
            match prev {
                Some(v) => std::env::set_var("VICTORY_MENU_FILE", v),
                None => std::env::remove_var("VICTORY_MENU_FILE"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn screen_effects_default_on_and_nv_heap_is_read_only() {
        let mut menu = settings_test_menu();
        for key in [
            "VICTORY_NO_VIGNETTE",
            "VICTORY_NO_AIM_VIGNETTE",
            "VICTORY_NO_SCREEN_GRADIENT",
            "VICTORY_NO_SCREEN_OVERLAY",
            "VICTORY_NO_LENS_FLARE",
            "VICTORY_NO_DOF",
        ] {
            let row = ITEMS.iter().position(|i| i.var == key).unwrap();
            assert_eq!(default_value(&ITEMS[row]), "", "{key}");
            assert_eq!(shown_value(&ITEMS[row], ""), "ON", "{key}");
            assert_eq!(shown_value(&ITEMS[row], "1"), "OFF", "{key}");
        }
        let nv_row = ITEMS.iter().position(|i| i.var == NV_HEAP).unwrap();
        assert!(menu.hidden(nv_row), "empty NV_HEAP row stays hidden");
        menu.values[nv_row] = "2048 MB (OK)".to_owned();
        assert!(!menu.hidden(nv_row));
        assert!(!menu.change(nv_row, 1), "NV_HEAP row does not cycle with arrows");
        assert!(menu.note.contains("2048 MB"));

        // Elevated UAC script properly quotes paths with spaces and apostrophes.
        let ps = build_nv_profile_uac_script(r"C:\Games\Mahan's Dump\victory.exe", 2048);
        assert!(ps.contains(r"'C:\Games\Mahan''s Dump\victory.exe'"), "{ps}");
        assert!(ps.contains("-Verb RunAs") && ps.contains("'nv-profile','--mb','2048'"), "{ps}");
        assert!(ps.contains("1223"), "{ps}");

        // Exit codes map to label updates, cancel notice, or CLI fallback hint.
        let (lbl_ok, note_ok) = nv_heap_outcome(Some(0), 2048);
        assert_eq!(lbl_ok.as_deref(), Some("2048 MB (SET - RESTART TO APPLY)"));
        assert!(note_ok.contains("RESTART"));
        assert_eq!(nv_heap_outcome(Some(1223), 2048), (None, "ADMIN PROMPT CANCELLED".to_owned()));
        let (lbl_err, note_err) = nv_heap_outcome(Some(1), 2048);
        assert!(lbl_err.is_none() && note_err.contains("NV-PROFILE --MB 2048"));

        // Pressing Enter when already 2048 MB asks for confirmation instead of popping UAC immediately.
        menu.apply_nv_heap(false);
        assert_eq!(menu.note, CONFIRM_NV_HEAP_REAPPLY);
    }

    #[test]
    fn wheel_and_edge_scroll_keeps_viewport_steady() {
        // Stepping inside the visible window leaves `scroll` untouched.
        assert_eq!(keep_in_view(4, 4, 40, 12), 4);
        assert_eq!(keep_in_view(4, 15, 40, 12), 4);
        assert_eq!(keep_in_view(4, 16, 40, 12), 5);
        assert_eq!(keep_in_view(4, 3, 40, 12), 3);
        // Wheel clamps at list edges instead of wrapping.
        assert_eq!(scroll_wheel(0, 0, 40, 12, -1), (0, 0));
        assert_eq!(scroll_wheel(5, 2, 40, 12, 1), (6, 3));
        assert_eq!(scroll_wheel(39, 28, 40, 12, 1), (39, 28));
    }

    #[test]
    fn pointer_hit_test_maps_scaled_client_clicks_to_menu_rows() {
        let (pw, ph) = menu_size(100);
        let layout = MenuLayout {
            frame_w: 1920,
            frame_h: 1080,
            dst_x: (1920 - pw) / 2,
            dst_y: (1080 - ph) / 2,
            panel_w: pw,
            panel_h: ph,
            pct: 100,
        };
        let first_y = layout.dst_y + list_first_y(100);
        let row_h = list_row_height(100);
        let ev = |x, y, cw, ch| crate::MenuPointerEvent {
            kind: crate::MenuPointerKind::LeftDown,
            x,
            y,
            client_w: cw,
            client_h: ch,
        };
        let mid_x = (layout.dst_x + 160) as i32;
        // Exact 1:1 resolution hits row 0 and row 3.
        assert_eq!(hit_test_row(layout, ev(mid_x, first_y as i32 + 2, 1920, 1080), 0, 12), Some(0));
        assert_eq!(hit_test_row(layout, ev(mid_x, (first_y + 3 * row_h + 2) as i32, 1920, 1080), 0, 12), Some(3));
        // Scaled window (half size) maps into the same back-buffer row.
        assert_eq!(hit_test_row(layout, ev(mid_x / 2, ((first_y + 2 * row_h + 4) / 2) as i32, 960, 540), 0, 12), Some(2));
        // Row offset (empty import picker header notice) skips slot 0 cleanly.
        assert_eq!(hit_test_row(layout, ev(mid_x, first_y as i32 + 2, 1920, 1080), 1, 1), None);
        assert_eq!(hit_test_row(layout, ev(mid_x, (first_y + row_h + 2) as i32, 1920, 1080), 1, 1), Some(0));
        // Outside left/right border, inside scrollbar gutter, or above header returns None.
        assert_eq!(hit_test_row(layout, ev((layout.dst_x + 2) as i32, first_y as i32 + 2, 1920, 1080), 0, 12), None);
        assert_eq!(hit_test_row(layout, ev((layout.dst_x + pw - 8) as i32, first_y as i32 + 2, 1920, 1080), 0, 12), None);
        assert_eq!(hit_test_row(layout, ev(mid_x, (layout.dst_y + 10) as i32, 1920, 1080), 0, 12), None);
        assert_eq!(hit_test_row(layout, ev(mid_x, (first_y + 12 * row_h + 5) as i32, 1920, 1080), 0, 12), None);

        // Clicking a category tab pill switches the active tab cleanly.
        let mut menu = settings_test_menu();
        let mut pressed = Vec::new();
        let (tx0, ty0, tx1, ty1) = tab_pill_rect(pw, 100, 2);
        let tab_ev = ev((layout.dst_x + (tx0 + tx1) / 2) as i32, (layout.dst_y + (ty0 + ty1) / 2) as i32, 1920, 1080);
        assert_eq!(hit_test_tab(layout, tab_ev), Some(MenuTab::Controls));
        menu.handle_pointer(layout, tab_ev, &mut pressed);
        assert_eq!(menu.tab, MenuTab::Controls);
        assert!(pressed.is_empty());

        // Clicking the left `<` stepper inside a value pill emits VK_LEFT; right `>` emits VK_RETURN.
        let (px0, px1) = value_pill_x(pw, 100);
        let left_arrow = ev((layout.dst_x + px0 + 6) as i32, (first_y + 4) as i32, 1920, 1080);
        let right_arrow = ev((layout.dst_x + px1 - 6) as i32, (first_y + 4) as i32, 1920, 1080);
        menu.handle_pointer(layout, left_arrow, &mut pressed);
        menu.handle_pointer(layout, right_arrow, &mut pressed);
        assert!(matches!(pressed.as_slice(), [MenuKey::Keyboard(VK_LEFT), MenuKey::Keyboard(VK_RETURN)]));

        // Clicking the header close `[X]` pill emits VK_ESCAPE.
        pressed.clear();
        let (cx0, cy0, cx1, cy1) = close_button_rect(pw, 100);
        let close_ev = ev((layout.dst_x + (cx0 + cx1) / 2) as i32, (layout.dst_y + (cy0 + cy1) / 2) as i32, 1920, 1080);
        assert!(hit_test_close(layout, close_ev));
        menu.handle_pointer(layout, close_ev, &mut pressed);
        assert!(matches!(pressed.as_slice(), [MenuKey::Keyboard(VK_ESCAPE)]));
    }

    #[test]
    fn category_tabs_partition_every_item_and_render_smoke() {
        let mut seen = vec![0usize; ITEMS.len() + ACTIONS.len()];
        for &tab in &[MenuTab::Display, MenuTab::Controls, MenuTab::Visuals, MenuTab::Engine, MenuTab::Actions] {
            let mut count = 0usize;
            for (row, hits) in seen.iter_mut().enumerate() {
                if tab.matches_row(row) {
                    *hits += 1;
                    count += 1;
                }
            }
            assert!(count > 0, "tab {tab:?} should not be empty");
        }
        for (row, &hits) in seen.iter().enumerate() {
            assert_eq!(hits, 1, "row {row} assigned to {hits} tabs");
        }

        // Render both F1 menu and compact/FG FPS pills cleanly into BGRA8 buffers.
        let menu = settings_test_menu_for(crate::streamline::GpuCaps::from_adapter(Some(0x10DE), "NVIDIA GeForce RTX 5080"));
        let (w, h) = menu_size(100);
        let pitch = (w * 4).next_multiple_of(256) as usize;
        let pic = menu.render_menu(w, h, 100, DXGI_FORMAT_B8G8R8A8_UNORM, pitch).unwrap();
        assert_eq!(pic.len(), pitch * h as usize);
        let (pw_base, ph_base) = pill_size_for("FPS: 60.0", 100);
        let (pw_fg, ph_fg) = pill_size_for("FPS: 60.0   FG: 120.0", 100);
        assert!(pw_base < pw_fg && pw_fg <= w && ph_base == ph_fg && ph_fg <= h);
        assert!(Menu::render_pill("FPS: 60.0", w, h, 100, DXGI_FORMAT_B8G8R8A8_UNORM, pitch).is_some());
        assert!(Menu::render_pill("FPS: 60.0   FG: 120.0", w, h, 100, DXGI_FORMAT_B8G8R8A8_UNORM, pitch).is_some());
    }

    #[test]
    fn first_person_is_live_and_cvv_defaults_off() {
        let mut menu = settings_test_menu();
        let fp_row = ITEMS.iter().position(|i| i.var == FIRST_PERSON).unwrap();
        assert!(live(&ITEMS[fp_row]));
        assert_eq!(default_value(&ITEMS[fp_row]), "");
        assert!(menu.change(fp_row, 1));
        assert!(crate::firstperson::on());
        assert!(menu.change(fp_row, 1));
        assert!(!crate::firstperson::on());

        let cvv_row = ITEMS.iter().position(|i| i.var == CVV).unwrap();
        assert!(!live(&ITEMS[cvv_row]));
        assert_eq!(default_value(&ITEMS[cvv_row]), "");
        assert_eq!(shown_value(&ITEMS[cvv_row], ""), "OFF");
        assert_eq!(shown_value(&ITEMS[cvv_row], "1"), "ON");
    }

    #[test]
    fn antilag2_and_even_pacing_are_live_toggles() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved_al = std::env::var_os("VICTORY_ANTILAG2");
        let saved_ep = std::env::var_os("VICTORY_EVEN_PACING");
        let prev_al = crate::antilag::enabled();
        let prev_ep = crate::frame::even_pacing();

        let mut menu = settings_test_menu();
        let al_row = ITEMS.iter().position(|i| i.var == "VICTORY_ANTILAG2").unwrap();
        let ep_row = ITEMS.iter().position(|i| i.var == "VICTORY_EVEN_PACING").unwrap();
        assert!(live(&ITEMS[al_row]));
        assert!(live(&ITEMS[ep_row]));

        assert!(menu.change(al_row, 1));
        assert!(crate::antilag::enabled());
        assert!(menu.change(ep_row, 1));
        assert!(crate::frame::even_pacing());

        assert!(menu.change(al_row, 1));
        assert!(!crate::antilag::enabled());
        assert!(menu.change(ep_row, 1));
        assert!(!crate::frame::even_pacing());

        crate::antilag::set_enabled(prev_al);
        crate::frame::set_even_pacing(prev_ep);
        // SAFETY: serialised by `ENV_LOCK`; restore modified env vars.
        unsafe {
            match saved_al {
                Some(v) => std::env::set_var("VICTORY_ANTILAG2", v),
                None => std::env::remove_var("VICTORY_ANTILAG2"),
            }
            match saved_ep {
                Some(v) => std::env::set_var("VICTORY_EVEN_PACING", v),
                None => std::env::remove_var("VICTORY_EVEN_PACING"),
            }
        }
    }
}