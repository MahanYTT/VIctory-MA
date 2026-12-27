//! Lossless atomic persistence for `deck.json`, `<title>/settings.ini`,
//! `<title>/menu_style.ini`, `bindings.ini`, and `victory.toml`. Unknown keys
//! and comments are always preserved so newer `victory.exe` builds never lose
//! options, and only valid `victory.exe` settings keys are written into
//! `settings.ini`.

pub mod saves;

use deck_core::settings::{BINDINGS_PREF_KEYS, ENGINE_SETTINGS_KEYS};
use deck_core::{
    ConsoleProfile, DeckConfig, DeckError, GAME_EXE_NAME, QualityPreset, Upscaler, UpscalerMode,
    snap_density, snap_draw_scale,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const DEFAULT_BINDINGS_MAP: &[(&str, &str)] = &[
    ("nativeAim", "NativeAim"),
    ("aimSensitivity", "AimSensitivity"),
    ("sensitivity", "Sensitivity"),
    ("invertY", "InvertY"),
    ("menuMouse", "MenuMouse"),
    ("wheelWeaponSwitch", "WheelWeaponSwitch"),
    ("prompts", "Prompts"),
    ("nativeActions", "NativeActions"),
    ("autoPadLayout", "AutoPadLayout"),
    ("keyboardDriving", "KeyboardDriving"),
    ("vehicleAutoCenter", "VehicleAutoCenter"),
    ("sprintMode", "SprintMode"),
];

const BOOL_BINDINGS_PREFS: &[&str] = &[
    "nativeAim",
    "invertY",
    "menuMouse",
    "wheelWeaponSwitch",
    "nativeActions",
    "autoPadLayout",
    "keyboardDriving",
];

const VALID_HDR_PEAKS: &[&str] = &[
    "400", "500", "600", "700", "800", "900", "1000", "1100", "1200", "1300", "1400", "1500",
    "1600", "1700", "1800", "1900", "2000", "2500", "3000", "4000",
];
const VALID_HDR_PAPER_WHITES: &[&str] = &[
    "80", "100", "120", "150", "180", "203", "250", "300", "400", "500",
];
const VALID_SCALING_MODES: &[&str] = &[
    "1/1", "1/2", "2/3", "3/4", "4/5", "5/6", "7/8", "9/10", "11/12", "14/15", "29/30",
];
const VALID_SHARPENING: &[&str] = &[
    "off", "0.1", "0.2", "0.3", "0.4", "0.5", "0.6", "0.7", "0.8", "0.9", "1",
];
const VALID_PANEL_SCALES: &[&str] = &["75%", "100%", "125%", "150%", "200%"];
const VALID_FRAME_WARP_REACH: &[&str] = &["1.0", "1.5", "1.9", "2.5", "3.0", "4.0"];
const VALID_MOTION_BLUR_SCALE: &[&str] = &["0.25", "0.5", "0.75", "1", "1.5", "2"];
const VALID_MOTION_BLUR_LIMIT: &[&str] = &["4", "8", "12", "16", "24", "32"];
const VALID_STICK_SCALES: &[&str] = &[
    "25%", "50%", "60%", "70%", "80%", "90%", "100%", "110%", "120%", "130%", "140%", "150%",
    "175%", "200%",
];
const VALID_FRAME_RATES: &[&str] = &[
    "20", "30", "40", "60", "75", "90", "120", "144", "165", "240", "unlimited",
];
const VALID_NEURAL_SCALES: &[&str] = &["100%", "75%", "50%", "25%"];
const VALID_RT_PARTS_OFF: &[&str] = &[
    "all on",
    "no shadows",
    "no gi",
    "no gi + shadows",
    "no reflections",
    "all off",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextEncoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
}

fn decode_ini_bytes(bytes: &[u8]) -> Result<(String, TextEncoding), DeckError> {
    if let Some(raw) = bytes
        .strip_prefix(&[0xFF, 0xFE])
        .or_else(|| bytes.strip_prefix(&[0xFE, 0xFF]))
    {
        if !raw.len().is_multiple_of(2) {
            return Err(DeckError::Parse("invalid UTF-16 INI byte length".into()));
        }
        let little = bytes[0] == 0xFF;
        let units: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&p| {
                if little {
                    u16::from_le_bytes(p)
                } else {
                    u16::from_be_bytes(p)
                }
            })
            .collect();
        let text = String::from_utf16(&units)
            .map_err(|_| DeckError::Parse("invalid UTF-16 INI sequence".into()))?;
        return Ok((
            text,
            if little {
                TextEncoding::Utf16Le
            } else {
                TextEncoding::Utf16Be
            },
        ));
    }
    let stripped = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]);
    let enc = if stripped.is_some() {
        TextEncoding::Utf8Bom
    } else {
        TextEncoding::Utf8
    };
    let text = std::str::from_utf8(stripped.unwrap_or(bytes))
        .map_err(|_| DeckError::Parse("invalid UTF-8 INI encoding".into()))?;
    if text.contains('\0') {
        return Err(DeckError::Parse("INI contains unexpected NUL byte".into()));
    }
    Ok((text.to_owned(), enc))
}

fn encode_ini_bytes(text: &str, enc: TextEncoding) -> Vec<u8> {
    match enc {
        TextEncoding::Utf8 => text.as_bytes().to_vec(),
        TextEncoding::Utf8Bom => [&[0xEF, 0xBB, 0xBF][..], text.as_bytes()].concat(),
        TextEncoding::Utf16Le => [0xFF, 0xFE]
            .into_iter()
            .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
            .collect(),
        TextEncoding::Utf16Be => [0xFE, 0xFF]
            .into_iter()
            .chain(text.encode_utf16().flat_map(u16::to_be_bytes))
            .collect(),
    }
}

#[derive(Debug, Clone)]
pub struct DeckPaths {
    pub victory_home: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub deck_config_path: PathBuf,
    pub settings_ini_path: PathBuf,
    pub bindings_ini_path: PathBuf,
    pub victory_toml_path: PathBuf,
    pub default_victory_exe: PathBuf,
    pub rpc_status_path: PathBuf,
}

impl DeckPaths {
    pub fn resolve() -> Self {
        let victory_home = std::env::var_os("VICTORY_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| dirs::data_local_dir().map(|d| d.join("victory")))
            .or_else(|| dirs::cache_dir().map(|d| d.join("victory")))
            .unwrap_or_else(|| PathBuf::from(".victory"));

        let deck_dir = dirs::config_dir()
            .unwrap_or_else(|| victory_home.clone())
            .join("victory-deck");

        let data_dir = victory_home.join("data");
        let cache_dir = victory_home.join("cache");
        let logs_dir = victory_home.join("logs");

        let bindings_ini_path = resolve_default_bindings_path(&victory_home);

        Self {
            victory_home: victory_home.clone(),
            settings_ini_path: data_dir.join("settings.ini"),
            bindings_ini_path,
            victory_toml_path: victory_home.join("victory.toml"),
            default_victory_exe: victory_home.join("bin").join("victory.exe"),
            rpc_status_path: victory_home.join("rpc").join("status.json"),
            // A second profile, e.g. to try a build without touching this one.
            deck_config_path: std::env::var_os("VICTORY_DECK_CONFIG")
                .filter(|v| !v.is_empty())
                .map_or_else(|| deck_dir.join("deck.json"), PathBuf::from),
            data_dir,
            cache_dir,
            logs_dir,
        }
    }

    pub fn ensure_dirs(&self) -> Result<(), DeckError> {
        for dir in [
            &self.victory_home,
            &self.data_dir,
            &self.cache_dir,
            &self.logs_dir,
        ] {
            fs::create_dir_all(dir)?;
        }
        if let Some(parent) = self.deck_config_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if let Some(parent) = self.default_victory_exe.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(())
    }
}

fn resolve_default_bindings_path(victory_home: &Path) -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
        && dir.join("bindings.ini").is_file()
    {
        return dir.join("bindings.ini");
    }
    victory_home.join("bindings.ini")
}

/// Reads `<Game><TitleId ...>HEX</TitleId>` (hex) from `<game_dir>/MicrosoftGame.config`.
pub fn title_id_from_manifest(game_dir: &Path) -> Option<u32> {
    let text = fs::read_to_string(game_dir.join("MicrosoftGame.config")).ok()?;
    parse_title_id_xml(&text)
}

fn parse_title_id_xml(text: &str) -> Option<u32> {
    let lower = text.to_ascii_lowercase();
    let mut search = 0usize;
    while let Some(rel) = lower[search..].find("<titleid") {
        let start = search + rel;
        let after_tag = start + "<titleid".len();
        let next_byte = lower.as_bytes().get(after_tag).copied()?;
        if !(next_byte == b'>' || next_byte.is_ascii_whitespace()) {
            search = after_tag;
            continue;
        }
        let open_end = lower[after_tag..].find('>')? + after_tag;
        let value_start = open_end + 1;
        let close = lower[value_start..].find("</titleid>")?;
        let hex = text[value_start..value_start + close].trim();
        return u32::from_str_radix(hex, 16).ok();
    }
    None
}

/// Resolves the exact `settings.ini` path that `victory.exe` reads
/// (`<data_dir>/<TITLE_ID:08X>/settings.ini`).
pub fn resolve_settings_ini_path(paths: &DeckPaths, cfg: &DeckConfig) -> PathBuf {
    let data_dir = cfg.data_dir.as_deref().unwrap_or(&paths.data_dir);
    if let Some(ref game_dir) = cfg.game_dir
        && let Some(id) = title_id_from_manifest(game_dir)
    {
        return data_dir.join(format!("{id:08X}")).join("settings.ini");
    }
    // Reuse an existing per-title settings folder when `game_dir` is not picked yet.
    if let Ok(entries) = fs::read_dir(data_dir) {
        let mut found: Vec<PathBuf> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.is_dir() && p.join("settings.ini").is_file() {
                    Some(p.join("settings.ini"))
                } else {
                    None
                }
            })
            .collect();
        found.sort();
        if let Some(first) = found.into_iter().next() {
            return first;
        }
    }
    paths.settings_ini_path.clone()
}

pub fn resolve_title_dir(paths: &DeckPaths, cfg: &DeckConfig) -> PathBuf {
    let data_dir = cfg.data_dir.as_deref().unwrap_or(&paths.data_dir);
    if let Some(ref game_dir) = cfg.game_dir
        && let Some(id) = title_id_from_manifest(game_dir)
    {
        return data_dir.join(format!("{id:08X}"));
    }
    let default_title = data_dir.join(saves::DEFAULT_TITLE_ID);
    if default_title.is_dir() {
        return default_title;
    }
    if let Ok(entries) = fs::read_dir(data_dir) {
        let mut found: Vec<PathBuf> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.is_dir() && (p.join("saves").is_dir() || p.join("settings.ini").is_file()) {
                    Some(p)
                } else {
                    None
                }
            })
            .collect();
        found.sort();
        if let Some(first) = found.into_iter().next() {
            return first;
        }
    }
    default_title
}

pub fn resolve_menu_style_ini_path(paths: &DeckPaths, cfg: &DeckConfig) -> PathBuf {
    resolve_settings_ini_path(paths, cfg).with_file_name("menu_style.ini")
}

pub fn resolve_bindings_ini_path(paths: &DeckPaths, cfg: &DeckConfig) -> PathBuf {
    cfg.bindings_path
        .clone()
        .unwrap_or_else(|| paths.bindings_ini_path.clone())
}

pub fn atomic_write(path: &Path, contents: &str) -> Result<(), DeckError> {
    atomic_write_bytes(path, contents.as_bytes())
}

pub fn atomic_write_bytes(path: &Path, contents: &[u8]) -> Result<(), DeckError> {
    use std::io::Write;
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file.tmp");
    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{fname}.{}.{seq}.tmp", std::process::id()));

    let write_res = (|| -> Result<(), DeckError> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

fn strip_inline_comment(rhs: &str) -> &str {
    let rhs = rhs.trim();
    let bytes = rhs.as_bytes();
    let mut start = 0usize;
    if bytes.first() == Some(&b'#') {
        let hex_len = bytes[1..]
            .iter()
            .take_while(|b| b.is_ascii_hexdigit())
            .count();
        let after = 1 + hex_len;
        if matches!(hex_len, 3 | 6 | 8)
            && (after == bytes.len() || bytes[after].is_ascii_whitespace())
        {
            start = after;
        }
    }
    for (rel, &b) in bytes[start..].iter().enumerate() {
        let idx = start + rel;
        if (b == b';' || b == b'#') && (idx == 0 || bytes[idx - 1].is_ascii_whitespace()) {
            return rhs[..idx].trim();
        }
    }
    rhs
}

fn parse_ini_kv(raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in raw.trim_start_matches('\u{feff}').lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with(';')
            || trimmed.starts_with('[')
        {
            continue;
        }
        let Some((k, rhs)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = strip_inline_comment(rhs);
        if !key.is_empty() {
            map.insert(key.to_owned(), val.to_owned());
        }
    }
    map
}

fn parse_victory_toml_game_dir(path: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let t = line.trim();
        if let Some((k, rhs)) = t.split_once('=')
            && k.trim() == "game_dir"
        {
            let v = rhs.trim();
            let unq = if let Some(r) = v.strip_prefix('\'') {
                r.split('\'').next().map(|s| s.to_owned())
            } else if let Some(r) = v.strip_prefix('"') {
                r.split('"').next().map(|s| s.replace("\\\\", "\\"))
            } else {
                None
            };
            if let Some(dir) = unq.filter(|s| !s.is_empty()) {
                let p = PathBuf::from(dir);
                if p.join(GAME_EXE_NAME).is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn current_exe_game_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.to_path_buf();
    dir.join(GAME_EXE_NAME).is_file().then_some(dir)
}

fn detect_game_dir(paths: &DeckPaths) -> Option<PathBuf> {
    if let Some(env_dir) = std::env::var_os("VICTORY_GAME_DIR").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_dir);
        if p.join(GAME_EXE_NAME).is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        if dir.join(GAME_EXE_NAME).is_file() {
            return Some(dir.to_path_buf());
        }
        if let Some(p) = parse_victory_toml_game_dir(&dir.join("victory.toml")) {
            return Some(p);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join(GAME_EXE_NAME).is_file() {
            return Some(cwd);
        }
        if let Some(p) = parse_victory_toml_game_dir(&cwd.join("victory.toml")) {
            return Some(p);
        }
    }
    parse_victory_toml_game_dir(&paths.victory_toml_path)
}

fn parse_pct(v: &str) -> Option<u8> {
    v.trim().trim_end_matches('%').parse::<u8>().ok()
}

fn parse_resolution(v: &str) -> Option<(u32, u32)> {
    let (w, h) = v.trim().split_once('x')?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

fn bindings_pref_pair(raw_key: &str) -> Option<(&'static str, &'static str)> {
    let lower = raw_key.to_ascii_lowercase();
    for &(deck_key, ini_key) in DEFAULT_BINDINGS_MAP {
        if lower == deck_key.to_ascii_lowercase() || lower == ini_key.to_ascii_lowercase() {
            return Some((deck_key, ini_key));
        }
    }
    match lower.as_str() {
        "mousesensitivity" => Some(("aimSensitivity", "AimSensitivity")),
        "auto_pad_layout" => Some(("autoPadLayout", "AutoPadLayout")),
        "keyboard_driving" => Some(("keyboardDriving", "KeyboardDriving")),
        "vehicle_auto_center" => Some(("vehicleAutoCenter", "VehicleAutoCenter")),
        "native_actions" => Some(("nativeActions", "NativeActions")),
        "wheel_weapon_switch" => Some(("wheelWeaponSwitch", "WheelWeaponSwitch")),
        _ => None,
    }
}

fn bindings_ini_key(deck_key: &str) -> Option<&'static str> {
    DEFAULT_BINDINGS_MAP
        .iter()
        .find(|&&(dk, _)| dk == deck_key)
        .map(|&(_, ik)| ik)
}

fn parse_bool_word(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "yes" => Some(true),
        "0" | "off" | "false" | "no" => Some(false),
        _ => None,
    }
}

fn normalize_perf_overlay_from_ini(v: &str) -> Option<&'static str> {
    match v.trim().to_ascii_lowercase().as_str() {
        "0" | "off" | "false" | "no" => Some("off"),
        "1" | "mini" | "small" | "on" | "true" | "yes" => Some("small"),
        "2" | "medium" | "full" => Some("medium"),
        _ => None,
    }
}

fn perf_overlay_to_ini(v: &str) -> Option<&'static str> {
    match v.trim().to_ascii_lowercase().as_str() {
        "0" | "off" | "false" | "no" => Some("0"),
        "1" | "mini" | "small" | "on" | "true" | "yes" => Some("1"),
        "2" | "medium" | "full" => Some("2"),
        _ => None,
    }
}

/// Imports existing `menu_style.ini`, `settings.ini`, and `bindings.ini` values
/// into `cfg` on boot whenever those files exist, preserving in-game F10 edits.
fn hydrate_from_ini(paths: &DeckPaths, cfg: &mut DeckConfig) {
    let menu_path = resolve_menu_style_ini_path(paths, cfg);
    if let Ok(bytes) = fs::read(&menu_path)
        && let Ok((raw, _)) = decode_ini_bytes(&bytes)
    {
        let kv = parse_ini_kv(&raw);
        for (k, v) in kv {
            if k.eq_ignore_ascii_case("console") {
                match v.to_ascii_lowercase().as_str() {
                    "series-s" => cfg.console = ConsoleProfile::SeriesS,
                    "series-x" => cfg.console = ConsoleProfile::SeriesX,
                    "ps5-pro" => cfg.console = ConsoleProfile::Ps5Pro,
                    _ => {}
                }
            } else if k.eq_ignore_ascii_case("perf_overlay")
                && let Some(norm) = normalize_perf_overlay_from_ini(&v)
            {
                cfg.extra_ini.insert("perfOverlay".into(), norm.into());
            }
        }
    }

    let settings_path = resolve_settings_ini_path(paths, cfg);
    if let Ok(raw) = fs::read_to_string(&settings_path) {
        let kv = parse_ini_kv(&raw);
        let mut changed = false;
        let sharpener_is_nis = kv
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("upscaler_sharpener") && v.eq_ignore_ascii_case("nis"));
        for (k, v) in kv {
            let lower_k = k.to_ascii_lowercase();
            if v.eq_ignore_ascii_case("default") {
                let is_typed_field = matches!(
                    lower_k.as_str(),
                    "resolution"
                        | "upscaler"
                        | "upscaler_mode"
                        | "frame_generation"
                        | "texture_detail"
                        | "draw_scale"
                        | "crowd_density"
                        | "traffic_density"
                );
                if lower_k == "rain_fix" || (!is_typed_field && ENGINE_SETTINGS_KEYS.contains(&lower_k.as_str())) {
                    cfg.extra_ini.insert(lower_k, "default".into());
                }
                continue;
            }
            match lower_k.as_str() {
                "resolution" => {
                    if let Some((w, h)) = parse_resolution(&v)
                        && (cfg.output_width != w || cfg.output_height != h)
                    {
                        cfg.output_width = w;
                        cfg.output_height = h;
                        changed = true;
                    }
                }
                "upscaler" => {
                    let parsed = match v.to_ascii_lowercase().as_str() {
                        "dlss" if sharpener_is_nis && cfg.upscaler == Upscaler::Nis => Upscaler::Nis,
                        "dlss" => Upscaler::Dlss,
                        "fsr" => Upscaler::Fsr,
                        "xess" => Upscaler::Xess,
                        "nis" => Upscaler::Nis,
                        "off" => Upscaler::Off,
                        _ => cfg.upscaler,
                    };
                    if cfg.upscaler != parsed {
                        cfg.upscaler = parsed;
                        changed = true;
                    }
                }
                "upscaler_mode" => {
                    let parsed = match v.to_ascii_lowercase().as_str() {
                        "ultra performance" => UpscalerMode::UltraPerformance,
                        "performance" => UpscalerMode::Performance,
                        "balanced" => UpscalerMode::Balanced,
                        "quality" => UpscalerMode::Quality,
                        "ultra quality" => UpscalerMode::UltraQuality,
                        "native" => UpscalerMode::Native,
                        _ => cfg.upscaler_mode,
                    };
                    if cfg.upscaler_mode != parsed {
                        cfg.upscaler_mode = parsed;
                        changed = true;
                    }
                }
                "frame_generation" => {
                    let parsed = match v.to_ascii_lowercase().as_str() {
                        "off" | "0" | "1" => 1,
                        "2x" | "2" => 2,
                        "3x" | "3" => 3,
                        "4x" | "4" | "6x" | "6" => 4,
                        _ => cfg.frame_gen_mult,
                    };
                    if cfg.frame_gen_mult != parsed {
                        cfg.frame_gen_mult = parsed;
                        changed = true;
                    }
                }
                "texture_detail" => {
                    let parsed = match v.to_ascii_lowercase().as_str() {
                        "full" | "0" => 0,
                        "1 level down" | "1" => 1,
                        "2 levels down" | "2" => 2,
                        _ => cfg.texture_detail_drop,
                    };
                    if cfg.texture_detail_drop != parsed {
                        cfg.texture_detail_drop = parsed;
                        changed = true;
                    }
                }
                "draw_scale" => {
                    if let Some(p) = parse_pct(&v) {
                        let snapped = snap_draw_scale(p);
                        if cfg.draw_scale_pct != snapped {
                            cfg.draw_scale_pct = snapped;
                            changed = true;
                        }
                    }
                }
                "crowd_density" => {
                    if let Some(p) = parse_pct(&v) {
                        let snapped = snap_density(p);
                        if cfg.crowd_density_pct != snapped {
                            cfg.crowd_density_pct = snapped;
                            changed = true;
                        }
                    }
                }
                "traffic_density" => {
                    if let Some(p) = parse_pct(&v) {
                        let snapped = snap_density(p);
                        if cfg.traffic_density_pct != snapped {
                            cfg.traffic_density_pct = snapped;
                            changed = true;
                        }
                    }
                }
                "rain_fix" => {
                    if let Some(on) = parse_bool_word(&v) {
                        cfg.extra_ini
                            .insert("rain_fix".into(), if on { "on" } else { "off" }.into());
                        if cfg.rain_fix != on {
                            cfg.rain_fix = on;
                            changed = true;
                        }
                    }
                }
                other if ENGINE_SETTINGS_KEYS.contains(&other) => {
                    cfg.extra_ini.insert(other.to_owned(), v);
                }
                _ => {}
            }
        }
        if changed {
            cfg.preset = QualityPreset::Custom;
        }
    }

    let bindings_path = resolve_bindings_ini_path(paths, cfg);
    if let Ok(raw) = fs::read_to_string(&bindings_path) {
        let kv = parse_ini_kv(&raw);
        for (k, v) in kv {
            if let Some((deck_key, _ini_key)) = bindings_pref_pair(&k) {
                if BOOL_BINDINGS_PREFS.contains(&deck_key) {
                    if let Some(on) = parse_bool_word(&v) {
                        cfg.extra_ini
                            .insert(deck_key.to_owned(), if on { "on" } else { "off" }.into());
                    }
                } else {
                    cfg.extra_ini.insert(deck_key.to_owned(), v);
                }
            } else if !k.eq_ignore_ascii_case("Enabled") {
                if let Some(existing_key) = cfg
                    .keybinds
                    .keys()
                    .find(|ek| ek.eq_ignore_ascii_case(&k))
                    .cloned()
                {
                    cfg.keybinds.insert(existing_key, v);
                } else {
                    cfg.keybinds.insert(k, v);
                }
            }
        }
    }
}

pub fn load_config(paths: &DeckPaths) -> DeckConfig {
    load_config_inner(paths, false)
}

/// Loads config in embedded single-exe mode: `game_dir` must be beside the
/// running `victory.exe` (or explicitly passed via `VICTORY_GAME_DIR`), never
/// silently latched from an old `deck.json` or `victory.toml`.
pub fn load_config_for_embedded(paths: &DeckPaths) -> DeckConfig {
    load_config_inner(paths, true)
}

fn load_config_inner(paths: &DeckPaths, embedded: bool) -> DeckConfig {
    let existed = paths.deck_config_path.is_file();
    let mut cfg: DeckConfig = if existed {
        fs::read_to_string(&paths.deck_config_path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    } else {
        DeckConfig::default()
    };

    if let Some(exe_game_dir) = current_exe_game_dir() {
        cfg.game_dir = Some(exe_game_dir);
    } else if embedded {
        cfg.game_dir = std::env::var_os("VICTORY_GAME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.join(GAME_EXE_NAME).is_file());
    } else if !cfg.has_valid_game_dir()
        && let Some(found) = detect_game_dir(paths)
    {
        cfg.game_dir = Some(found);
    }

    // Always re-hydrate live INI files on boot so in-game F10 edits survive.
    hydrate_from_ini(paths, &mut cfg);
    cfg
}

pub fn save_config(paths: &DeckPaths, cfg: &DeckConfig) -> Result<(), DeckError> {
    let json = serde_json::to_string_pretty(cfg)
        .map_err(|e| DeckError::Parse(format!("serializing deck.json: {e}")))?;
    atomic_write(&paths.deck_config_path, &json)?;
    sync_settings_ini(paths, cfg)?;
    sync_menu_style_ini(paths, cfg)?;
    sync_bindings_ini(paths, cfg)?;
    sync_victory_toml(paths, cfg)?;
    Ok(())
}

/// Patch-writes key=value pairs into an INI file case-insensitively without
/// deleting comments, section headers, or unknown keys belonging to newer builds.
pub fn patch_ini(existing: &str, updates: &BTreeMap<String, String>) -> String {
    let has_bom = existing.starts_with('\u{feff}');
    let body = existing.strip_prefix('\u{feff}').unwrap_or(existing);
    let eol = if body.contains("\r\n") { "\r\n" } else { "\n" };
    let lower_updates: BTreeMap<String, (&str, &str)> = updates
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), (k.as_str(), v.as_str())))
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut lines: Vec<String> = Vec::new();

    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with(';')
            || trimmed.starts_with('[')
        {
            lines.push(line.to_string());
            continue;
        }
        if let Some((k, _)) = line.split_once('=') {
            let key = k.trim();
            let lower_key = key.to_ascii_lowercase();
            if let Some(&(canon_key, new_val)) = lower_updates.get(&lower_key) {
                lines.push(format!("{canon_key} = {new_val}"));
                seen.insert(lower_key);
                continue;
            }
        }
        lines.push(line.to_string());
    }

    for (k, v) in updates {
        let lower_key = k.to_ascii_lowercase();
        if !seen.contains(&lower_key) {
            lines.push(format!("{k} = {v}"));
        }
    }

    let mut out = if has_bom {
        String::from("\u{feff}")
    } else {
        String::new()
    };
    out.push_str(&lines.join(eol));
    out.push_str(eol);
    out
}

fn texture_detail_ini(drop_levels: u8) -> &'static str {
    match drop_levels {
        0 => "full",
        1 => "1 level down",
        _ => "2 levels down",
    }
}

fn is_valid_hdr_level(s: &str) -> bool {
    s.parse::<u32>()
        .ok()
        .is_some_and(|n| n <= 100 && n % 5 == 0)
}

fn normalize_engine_value(key: &str, val: &str) -> Option<String> {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("default") {
        return Some("default".into());
    }
    let lower = trimmed.to_ascii_lowercase();
    match key {
        "frame_generator" => match lower.as_str() {
            "dlss" | "dlssg" => Some("dlss".into()),
            "fsr" | "fsrfg" => Some("fsr".into()),
            "xess" | "xessfg" => Some("xess".into()),
            "auto" => Some("default".into()),
            _ => None,
        },
        "frame_generation" => match lower.as_str() {
            "off" | "0" | "1" => Some("off".into()),
            "2x" | "2" => Some("2x".into()),
            "3x" | "3" => Some("3x".into()),
            "4x" | "4" | "6x" | "6" => Some("4x".into()),
            _ => None,
        },
        "upscaler" => match lower.as_str() {
            "off" | "dlss" | "fsr" | "xess" => Some(lower),
            "nis" => Some("dlss".into()),
            _ => None,
        },
        "texture_detail" => match lower.as_str() {
            "0" | "full" => Some("full".into()),
            "1" | "1 level down" => Some("1 level down".into()),
            "2" | "2 levels down" => Some("2 levels down".into()),
            _ => None,
        },
        "frame_rate" => match lower.as_str() {
            "uncapped" | "0" | "1000" | "unlimited" => Some("unlimited".into()),
            other if VALID_FRAME_RATES.contains(&other) => Some(other.to_owned()),
            _ => None,
        },
        "gamma" => trimmed
            .parse::<u32>()
            .ok()
            .filter(|&n| n <= 30)
            .map(|n| n.to_string()),
        "hdr_brightness" | "hdr_black_level" => is_valid_hdr_level(trimmed).then(|| trimmed.to_owned()),
        "hdr_peak_brightness" => VALID_HDR_PEAKS
            .contains(&trimmed)
            .then(|| trimmed.to_owned()),
        "hdr_paper_white" => VALID_HDR_PAPER_WHITES
            .contains(&trimmed)
            .then(|| trimmed.to_owned()),
        "scaling_mode" => VALID_SCALING_MODES
            .contains(&trimmed)
            .then(|| trimmed.to_owned()),
        "sync_interval" => matches!(trimmed, "1" | "2" | "3" | "4").then(|| trimmed.to_owned()),
        "upscaler_sharpening" => match lower.as_str() {
            "0" | "0.0" | "off" => Some("off".into()),
            "1" | "1.0" => Some("1".into()),
            other if VALID_SHARPENING.contains(&other) => Some(other.to_owned()),
            _ => None,
        },
        "first_person_fov" => trimmed
            .parse::<u32>()
            .ok()
            .filter(|&n| (70..=120).contains(&n))
            .map(|n| n.to_string()),
        "panel_scale" => VALID_PANEL_SCALES
            .contains(&trimmed)
            .then(|| trimmed.to_owned()),
        "frame_warp_reach" => match trimmed {
            "1" => Some("1.0".into()),
            "3" => Some("3.0".into()),
            "4" => Some("4.0".into()),
            other if VALID_FRAME_WARP_REACH.contains(&other) => Some(other.to_owned()),
            _ => None,
        },
        "motion_blur_scale" => match trimmed {
            "1.0" => Some("1".into()),
            "2.0" => Some("2".into()),
            other if VALID_MOTION_BLUR_SCALE.contains(&other) => Some(other.to_owned()),
            _ => None,
        },
        "motion_blur_limit" => VALID_MOTION_BLUR_LIMIT
            .contains(&trimmed)
            .then(|| trimmed.to_owned()),
        "left_stick_sensitivity" | "right_stick_sensitivity" => VALID_STICK_SCALES
            .contains(&trimmed)
            .then(|| trimmed.to_owned()),
        "left_stick_curve" | "right_stick_curve" => {
            matches!(lower.as_str(), "linear" | "quadratic").then_some(lower)
        }
        "neural_rendering_scale" => VALID_NEURAL_SCALES
            .contains(&trimmed)
            .then(|| trimmed.to_owned()),
        "taa" => matches!(trimmed, "0" | "1" | "2").then(|| trimmed.to_owned()),
        "rt_parts_off" => VALID_RT_PARTS_OFF
            .contains(&lower.as_str())
            .then_some(lower),
        "light_cache" | "colour_filter" | "occlusion_batch" | "anti_lag" | "shadow_smoothing" => {
            parse_bool_word(&lower).map(|on| if on { "on" } else { "off" }.into())
        }
        "first_person" => match lower.as_str() {
            "off" | "0" | "false" | "no" => Some("off".into()),
            "on" | "1" | "true" | "yes" | "everywhere" => Some("on".into()),
            "vehicles" | "vehicle" | "car" | "cars" | "2" => Some("vehicles".into()),
            _ => None,
        },
        _ => Some(trimmed.to_owned()),
    }
}

fn extra_trimmed<'a>(cfg: &'a DeckConfig, key: &str) -> Option<&'a str> {
    cfg.extra_ini
        .get(key)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
}

/// Maps curated Wave 1–3 launch-env settings persisted in `DeckConfig` to their
/// exact `VICTORY_*` environment variables.
///
/// Only non-default values are emitted so untouched settings preserve the
/// runtime's defaults and older `deck.json` configs produce an empty map.
pub fn build_launch_env(cfg: &DeckConfig) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();

    // Opt-in toggles (default off -> emit "=1" only when explicitly enabled).
    for (key, var) in [
        ("fastLighting", "VICTORY_FAST_LIGHTING"),
        ("sharpSunShadows", "VICTORY_SHARP_SUN_SHADOWS"),
        ("sunAlphaRt", "VICTORY_SUN_ALPHA_RT"),
        ("rawReflections", "VICTORY_RAW_REFLECTIONS"),
        ("fastVrs", "VICTORY_FAST_VRS"),
        ("mipBiasStatic", "VICTORY_MIP_BIAS_STATIC"),
        ("drawRecords80k", "VICTORY_DRAW_RECORDS_80K"),
        ("constantHeapOverflow", "VICTORY_CONSTANT_HEAP_OVERFLOW"),
        ("stereoAudio", "VICTORY_STEREO_AUDIO"),
        ("uiPlane4k", "VICTORY_4K_UI_PLANE"),
    ] {
        if extra_trimmed(cfg, key).and_then(parse_bool_word) == Some(true) {
            env.insert(var.into(), "1".into());
        }
    }

    // Resizable BAR defaults on; explicit opt-out passes `off`.
    if extra_trimmed(cfg, "resizableBar").and_then(parse_bool_word) == Some(false) {
        env.insert("VICTORY_RESIZABLE_BAR".into(), "off".into());
    }

    // Opt-out toggles (default on -> emit "=0" only when explicitly disabled).
    for (key, var) in [
        ("rrGlassGuides", "VICTORY_RR_GLASS_GUIDES"),
        ("rrFireflyDamper", "VICTORY_RR_FIREFLY_DAMPER"),
        ("fgRainFix", "VICTORY_FG_RAIN_FIX"),
        ("firstPersonSuite", "VICTORY_FIRST_PERSON_SUITE"),
        ("blobPack", "VICTORY_BLOB_PACK"),
        ("stabilityFixes", "VICTORY_STABILITY_FIXES"),
        ("spinFixes", "VICTORY_SPIN_FIXES"),
        ("detileGpuXor", "VICTORY_DETILE_GPU_XOR"),
    ] {
        if extra_trimmed(cfg, key).and_then(parse_bool_word) == Some(false) {
            env.insert(var.into(), "0".into());
        }
    }

    // Multi-switch opt-out toggles (default on -> disable companion switches when off).
    if extra_trimmed(cfg, "tdrRecovery").and_then(parse_bool_word) == Some(false) {
        env.insert("VICTORY_TDR_PURGE".into(), "0".into());
        env.insert("VICTORY_AUTO_DRED".into(), "0".into());
    }
    if extra_trimmed(cfg, "mipStreamingOpt").and_then(parse_bool_word) == Some(false) {
        env.insert("VICTORY_MIP_PACE".into(), "0".into());
        env.insert("VICTORY_MIP_HOLD".into(), "0".into());
        env.insert("VICTORY_MIP_AHEAD".into(), "0".into());
    }

    // Choice launch-env settings (emitted only when non-default).
    if let Some(raw) = extra_trimmed(cfg, "rtNearRadius")
        && !raw.eq_ignore_ascii_case("off")
        && !raw.eq_ignore_ascii_case("default")
        && let Ok(meters) = raw.parse::<u32>()
        && meters > 0
    {
        env.insert("VICTORY_RT_NEAR_RADIUS".into(), meters.to_string());
    }

    if let Some(raw) = extra_trimmed(cfg, "fgEdgeGuard") {
        let lower = raw.to_ascii_lowercase();
        if matches!(lower.as_str(), "standard" | "off") {
            env.insert("VICTORY_FG_EDGE_GUARD".into(), lower);
        }
    }

    if let Some(raw) = extra_trimmed(cfg, "gpuPacer") {
        match raw.to_ascii_lowercase().as_str() {
            "on" | "1" | "true" => {
                env.insert("VICTORY_GPU_PACER".into(), "1".into());
            }
            "off" | "0" | "false" => {
                env.insert("VICTORY_GPU_PACER".into(), "0".into());
            }
            _ => {}
        }
    }

    if let Some(raw) = extra_trimmed(cfg, "consolePreset") {
        // `apps/victory/src/hooks.rs::parse_console_preset` expects underscore names
        // (`series_s`, `series_x`, `ps5_pro`, `ps5`), not hyphenated profile slugs.
        let mapped = match raw.to_ascii_lowercase().as_str() {
            "series-s" | "series_s" | "seriess" => Some("series_s"),
            "series-x" | "series_x" | "seriesx" => Some("series_x"),
            "ps5-pro" | "ps5_pro" | "ps5pro" => Some("ps5_pro"),
            "ps5" => Some("ps5"),
            _ => None,
        };
        if let Some(preset) = mapped {
            env.insert("VICTORY_CONSOLE_PRESET".into(), preset.into());
        }
    }

    env
}

fn sync_settings_ini(paths: &DeckPaths, cfg: &DeckConfig) -> Result<(), DeckError> {
    let target = resolve_settings_ini_path(paths, cfg);
    let existing = fs::read_to_string(&target).unwrap_or_default();

    let mut map = BTreeMap::new();
    for (k, v) in &cfg.extra_ini {
        if ENGINE_SETTINGS_KEYS.contains(&k.as_str())
            && let Some(norm) = normalize_engine_value(k, v)
        {
            map.insert(k.clone(), norm);
        }
    }

    let upscaler = match cfg.upscaler {
        Upscaler::Nis => "dlss",
        other => other.ini_value(),
    };
    map.insert("upscaler".into(), upscaler.into());
    if cfg.upscaler == Upscaler::Nis {
        map.insert("upscaler_sharpener".into(), "nis".into());
    }
    map.insert("upscaler_mode".into(), cfg.upscaler_mode.ini_value().into());
    map.insert(
        "frame_generation".into(),
        match cfg.frame_gen_mult {
            0 | 1 => "off",
            2 => "2x",
            3 => "3x",
            _ => "4x",
        }
        .into(),
    );
    map.insert(
        "resolution".into(),
        format!("{}x{}", cfg.output_width, cfg.output_height),
    );
    map.insert(
        "draw_scale".into(),
        format!("{}%", snap_draw_scale(cfg.draw_scale_pct)),
    );
    map.insert(
        "crowd_density".into(),
        format!("{}%", snap_density(cfg.crowd_density_pct)),
    );
    map.insert(
        "traffic_density".into(),
        format!("{}%", snap_density(cfg.traffic_density_pct)),
    );
    map.insert(
        "texture_detail".into(),
        texture_detail_ini(cfg.texture_detail_drop).into(),
    );

    // Respect `rain_fix = "default"` so `VICTORY_RAIN_FIX` remains active.
    let rain_fix_default = cfg
        .extra_ini
        .get("rain_fix")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("default"));
    map.insert(
        "rain_fix".into(),
        if rain_fix_default {
            "default"
        } else if cfg.rain_fix {
            "on"
        } else {
            "off"
        }
        .into(),
    );

    let out = patch_ini(&existing, &map);
    if let Ok(existing) = fs::read_to_string(&target)
        && out == existing
    {
        return Ok(());
    }
    atomic_write(&target, &out)
}

fn sync_menu_style_ini(paths: &DeckPaths, cfg: &DeckConfig) -> Result<(), DeckError> {
    let target = resolve_menu_style_ini_path(paths, cfg);
    let previous = match fs::read(&target) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(DeckError::Io(e)),
    };
    let (existing, enc) = match previous.as_deref() {
        Some(bytes) => decode_ini_bytes(bytes)?,
        None => (String::new(), TextEncoding::Utf8),
    };

    let mut map = BTreeMap::new();
    map.insert("console".into(), cfg.console.cli_value().into());
    if let Some(overlay) = cfg
        .extra_ini
        .get("perfOverlay")
        .and_then(|v| perf_overlay_to_ini(v))
    {
        map.insert("perf_overlay".into(), overlay.into());
    }

    let next_bytes = encode_ini_bytes(&patch_ini(&existing, &map), enc);
    if previous.as_deref() == Some(next_bytes.as_slice()) {
        return Ok(());
    }
    atomic_write_bytes(&target, &next_bytes)
}

fn sync_bindings_ini(paths: &DeckPaths, cfg: &DeckConfig) -> Result<(), DeckError> {
    let target = resolve_bindings_ini_path(paths, cfg);
    let exists = target.is_file();

    let mut updates = BTreeMap::new();
    for (k, v) in &cfg.keybinds {
        if !k.trim().is_empty() && !v.trim().is_empty() {
            updates.insert(k.trim().to_owned(), v.trim().to_owned());
        }
    }
    for &pref_key in BINDINGS_PREF_KEYS {
        if let Some(val) = cfg.extra_ini.get(pref_key)
            && let Some(ini_key) = bindings_ini_key(pref_key)
        {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                continue;
            }
            if BOOL_BINDINGS_PREFS.contains(&pref_key) {
                if let Some(on) = parse_bool_word(trimmed) {
                    updates.insert(ini_key.into(), if on { "1" } else { "0" }.into());
                }
            } else {
                updates.insert(ini_key.into(), trimmed.to_owned());
            }
        }
    }

    // Never create a partial bindings.ini that makes `mnk.rs` skip WASD/mouse defaults.
    if !exists {
        let has_core_movement = ["MoveUp", "MoveDown", "MoveLeft", "MoveRight"]
            .iter()
            .all(|req| updates.keys().any(|k| k.eq_ignore_ascii_case(req)));
        if updates.is_empty() || !has_core_movement {
            return Ok(());
        }
    }

    let existing = if exists {
        fs::read_to_string(&target)?
    } else {
        String::new()
    };
    let out = patch_ini(&existing, &updates);
    if !exists || out != existing {
        atomic_write(&target, &out)?;
    }
    Ok(())
}

fn sync_victory_toml(paths: &DeckPaths, cfg: &DeckConfig) -> Result<(), DeckError> {
    let exe_game_dir = current_exe_game_dir();
    let custom_game_dir = cfg
        .game_dir
        .as_ref()
        .filter(|dir| exe_game_dir.as_deref() != Some(dir.as_path()));

    if custom_game_dir.is_none() && cfg.cache_dir.is_none() && cfg.data_dir.is_none() {
        return Ok(());
    }
    let mut lines = vec![
        "# Generated by VIctory-MA Deck (preserves external dump paths only)".to_string(),
        "[paths]".to_string(),
    ];
    if let Some(game_dir) = custom_game_dir {
        lines.push(format!(
            "game_dir = '{}'",
            game_dir.to_string_lossy().replace('\'', "''")
        ));
    }
    if let Some(ref cache_dir) = cfg.cache_dir {
        lines.push(format!(
            "cache_dir = '{}'",
            cache_dir.to_string_lossy().replace('\'', "''")
        ));
    }
    if let Some(ref data_dir) = cfg.data_dir {
        lines.push(format!(
            "data_dir = '{}'",
            data_dir.to_string_lossy().replace('\'', "''")
        ));
    }
    lines.push(String::new());
    let out = lines.join("\n");
    if let Ok(existing) = fs::read_to_string(&paths.victory_toml_path)
        && existing == out
    {
        return Ok(());
    }
    atomic_write(&paths.victory_toml_path, &out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_ini_preserves_comments_sections_and_matches_case_insensitively() {
        let original = "# engine header\n[picture]\nfuture_flag = keep_me\nConsole = series-x\n";
        let mut updates = BTreeMap::new();
        updates.insert("console".into(), "ps5-pro".into());
        updates.insert("rain_fix".into(), "default".into());
        let patched = patch_ini(original, &updates);
        assert!(patched.contains("# engine header"));
        assert!(patched.contains("[picture]"));
        assert!(patched.contains("future_flag = keep_me"));
        assert!(patched.contains("console = ps5-pro"));
        assert!(!patched.contains("Console = series-x"));
        assert!(patched.contains("rain_fix = default"));
    }

    #[test]
    fn parse_ini_kv_preserves_hex_colors_without_truncating() {
        let kv = parse_ini_kv("dsLightbar = #9bf06a\nother = val # inline comment\nsemi = a;b ; trailing\n");
        assert_eq!(kv.get("dsLightbar").map(String::as_str), Some("#9bf06a"));
        assert_eq!(kv.get("other").map(String::as_str), Some("val"));
        assert_eq!(kv.get("semi").map(String::as_str), Some("a;b"));
    }

    /// The settings inspector names a variable for each launch-time setting.
    /// Hold it to what [`build_launch_env`] really emits.
    #[test]
    fn launch_env_table_names_the_variables_really_built() {
        use deck_core::settings::{ALL_SETTINGS, LAUNCH_ENV, SettingKind};
        for (key, vars) in &LAUNCH_ENV[..25] {
            let spec = ALL_SETTINGS.iter().find(|s| s.key == *key).unwrap();
            let options: &[&str] = match spec.kind {
                SettingKind::Choice(options) => options,
                _ => &["on", "off"],
            };
            let mut seen = std::collections::BTreeSet::new();
            for value in options {
                let mut cfg = DeckConfig::default();
                cfg.extra_ini.insert((*key).into(), (*value).into());
                seen.extend(build_launch_env(&cfg).into_keys());
            }
            assert_eq!(seen, vars.iter().map(|v| (*v).to_owned()).collect(), "{key}");
        }
    }

    #[test]
    fn title_id_xml_supports_attributes() {
        let xml = r#"<Game><TitleId Name="Test" id="1">1234ABCD</TitleId></Game>"#;
        assert_eq!(parse_title_id_xml(xml), Some(0x1234_ABCD));
        let xml_decoy = r#"<Game><TitleIdExtra>DEADBEEF</TitleIdExtra><TitleId>CAFEBABE</TitleId></Game>"#;
        assert_eq!(parse_title_id_xml(xml_decoy), Some(0xCAFE_BABE));
    }

    #[test]
    fn engine_value_normalization_matches_victory_ini() {
        assert_eq!(normalize_engine_value("frame_generator", "dlssg").as_deref(), Some("dlss"));
        assert_eq!(normalize_engine_value("frame_generator", "fsrfg").as_deref(), Some("fsr"));
        assert_eq!(normalize_engine_value("frame_generator", "xessfg").as_deref(), Some("xess"));
        assert_eq!(normalize_engine_value("texture_detail", "1").as_deref(), Some("1 level down"));
        assert_eq!(normalize_engine_value("frame_rate", "uncapped").as_deref(), Some("unlimited"));
        assert_eq!(normalize_engine_value("frame_generation", "6x").as_deref(), Some("4x"));
        assert_eq!(normalize_engine_value("rain_fix", "default").as_deref(), Some("default"));
        assert_eq!(normalize_engine_value("gamma", "30").as_deref(), Some("30"));
        assert!(normalize_engine_value("gamma", "31").is_none());
        assert_eq!(normalize_engine_value("hdr_brightness", "50").as_deref(), Some("50"));
        assert!(normalize_engine_value("hdr_brightness", "52").is_none());
        assert!(normalize_engine_value("hdr_peak_brightness", "1000").is_some());
        assert!(normalize_engine_value("hdr_peak_brightness", "999").is_none());
        assert!(normalize_engine_value("hdr_paper_white", "203").is_some());
        assert!(normalize_engine_value("scaling_mode", "29/30").is_some());
        assert!(normalize_engine_value("sync_interval", "4").is_some());
        assert!(normalize_engine_value("sync_interval", "5").is_none());
        assert!(normalize_engine_value("first_person_fov", "90").is_some());
        assert!(normalize_engine_value("first_person_fov", "60").is_none());
        assert!(normalize_engine_value("panel_scale", "125%").is_some());
        assert!(normalize_engine_value("frame_warp_reach", "1.9").is_some());
        assert!(normalize_engine_value("motion_blur_scale", "0.5").is_some());
        assert!(normalize_engine_value("motion_blur_limit", "16").is_some());
        assert!(normalize_engine_value("left_stick_sensitivity", "120%").is_some());
        assert_eq!(normalize_engine_value("upscaler", "nis").as_deref(), Some("dlss"));
        assert_eq!(normalize_engine_value("first_person", "vehicles").as_deref(), Some("vehicles"));
        assert_eq!(normalize_engine_value("first_person", "on").as_deref(), Some("on"));
        assert_eq!(normalize_engine_value("first_person", "off").as_deref(), Some("off"));
        assert!(normalize_engine_value("first_person", "invalid").is_none());
        assert_eq!(normalize_engine_value("anti_lag", "on").as_deref(), Some("on"));
        assert_eq!(normalize_engine_value("shadow_smoothing", "off").as_deref(), Some("off"));
    }

    #[test]
    fn menu_style_round_trips_utf16_and_ps5_pro_and_perf_overlay() {
        let dir = std::env::temp_dir().join(format!("victory-deck-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let settings_path = dir.join("settings.ini");
        let menu_path = dir.join("menu_style.ini");
        let initial = encode_ini_bytes("console = ps5-pro\r\nperf_overlay = 2\r\n", TextEncoding::Utf16Le);
        fs::write(&menu_path, &initial).unwrap();

        let paths = DeckPaths {
            victory_home: dir.clone(),
            data_dir: dir.clone(),
            cache_dir: dir.clone(),
            logs_dir: dir.clone(),
            deck_config_path: dir.join("deck.json"),
            settings_ini_path: settings_path,
            bindings_ini_path: dir.join("bindings.ini"),
            victory_toml_path: dir.join("victory.toml"),
            default_victory_exe: dir.join("victory.exe"),
            rpc_status_path: dir.join("status.json"),
        };
        let mut cfg = DeckConfig::default();
        hydrate_from_ini(&paths, &mut cfg);
        assert_eq!(cfg.console, ConsoleProfile::Ps5Pro);
        assert_eq!(cfg.extra_ini.get("perfOverlay").map(String::as_str), Some("medium"));

        sync_menu_style_ini(&paths, &cfg).unwrap();
        let after = fs::read(&menu_path).unwrap();
        let (decoded, enc) = decode_ini_bytes(&after).unwrap();
        assert_eq!(enc, TextEncoding::Utf16Le);
        assert!(decoded.contains("console = ps5-pro"));
        assert!(decoded.contains("perf_overlay = 2"));

        // Must NOT create a partial bindings.ini with only default extra keys.
        sync_bindings_ini(&paths, &cfg).unwrap();
        assert!(!paths.bindings_ini_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uses_all_134_engine_keys_and_12_bindings_prefs() {
        assert_eq!(ENGINE_SETTINGS_KEYS.len(), 134);
        assert_eq!(BINDINGS_PREF_KEYS.len(), 12);
        assert_eq!(DEFAULT_BINDINGS_MAP.len(), 12);
    }

    #[test]
    fn legacy_deck_json_deserializes_cleanly_with_empty_launch_env() {
        let older_json = r#"{
            "preset": "pretty",
            "console": "series-x",
            "upscaler": "dlss",
            "upscaler_mode": "quality",
            "frame_gen_mult": 2,
            "output_width": 2560,
            "output_height": 1440,
            "extra_ini": {
                "dlssPreset": "K",
                "gameLanguage": "en-US"
            }
        }"#;
        let cfg: DeckConfig = serde_json::from_str(older_json).unwrap();
        assert_eq!(cfg.preset, QualityPreset::Pretty);
        assert_eq!(cfg.console, ConsoleProfile::SeriesX);
        assert_eq!(cfg.extra_ini.get("dlssPreset").map(String::as_str), Some("K"));
        assert!(build_launch_env(&cfg).is_empty());

        let empty: DeckConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(empty.preset, QualityPreset::Good);
        assert_eq!(empty.console, ConsoleProfile::SeriesS);
        assert!(build_launch_env(&empty).is_empty());
    }

    #[test]
    fn build_launch_env_maps_all_22_curated_settings_and_skips_defaults() {
        let mut cfg = DeckConfig::default();
        assert!(build_launch_env(&cfg).is_empty());

        // Explicit defaults must still emit zero env vars.
        for (k, v) in [
            ("fastLighting", "off"),
            ("sharpSunShadows", "false"),
            ("sunAlphaRt", "off"),
            ("rtNearRadius", "off"),
            ("rawReflections", "off"),
            ("rrGlassGuides", "on"),
            ("rrFireflyDamper", "true"),
            ("fastVrs", "off"),
            ("mipBiasStatic", "off"),
            ("fgRainFix", "on"),
            ("fgEdgeGuard", "adaptive"),
            ("gpuPacer", "auto"),
            ("firstPersonSuite", "on"),
            ("consolePreset", "default"),
            ("blobPack", "on"),
            ("tdrRecovery", "on"),
            ("stabilityFixes", "on"),
            ("spinFixes", "on"),
            ("mipStreamingOpt", "on"),
            ("detileGpuXor", "on"),
            ("drawRecords80k", "off"),
            ("constantHeapOverflow", "off"),
            ("stereoAudio", "off"),
            ("uiPlane4k", "off"),
            ("resizableBar", "on"),
        ] {
            cfg.extra_ini.insert(k.into(), v.into());
        }
        assert!(build_launch_env(&cfg).is_empty());

        // Flip every single one of the 25 settings to a non-default value.
        for (k, v) in [
            ("fastLighting", "on"),
            ("sharpSunShadows", "on"),
            ("sunAlphaRt", "on"),
            ("rtNearRadius", "250"),
            ("rawReflections", "on"),
            ("rrGlassGuides", "off"),
            ("rrFireflyDamper", "off"),
            ("fastVrs", "on"),
            ("mipBiasStatic", "on"),
            ("fgRainFix", "off"),
            ("fgEdgeGuard", "standard"),
            ("gpuPacer", "on"),
            ("firstPersonSuite", "off"),
            ("consolePreset", "ps5-pro"),
            ("blobPack", "off"),
            ("tdrRecovery", "off"),
            ("stabilityFixes", "off"),
            ("spinFixes", "off"),
            ("mipStreamingOpt", "off"),
            ("detileGpuXor", "off"),
            ("drawRecords80k", "on"),
            ("constantHeapOverflow", "on"),
            ("stereoAudio", "on"),
            ("uiPlane4k", "on"),
            ("resizableBar", "off"),
        ] {
            cfg.extra_ini.insert(k.into(), v.into());
        }
        let env = build_launch_env(&cfg);
        let expected = [
            ("VICTORY_FAST_LIGHTING", "1"),
            ("VICTORY_SHARP_SUN_SHADOWS", "1"),
            ("VICTORY_SUN_ALPHA_RT", "1"),
            ("VICTORY_RT_NEAR_RADIUS", "250"),
            ("VICTORY_RAW_REFLECTIONS", "1"),
            ("VICTORY_RR_GLASS_GUIDES", "0"),
            ("VICTORY_RR_FIREFLY_DAMPER", "0"),
            ("VICTORY_FAST_VRS", "1"),
            ("VICTORY_MIP_BIAS_STATIC", "1"),
            ("VICTORY_FG_RAIN_FIX", "0"),
            ("VICTORY_FG_EDGE_GUARD", "standard"),
            ("VICTORY_GPU_PACER", "1"),
            ("VICTORY_FIRST_PERSON_SUITE", "0"),
            ("VICTORY_CONSOLE_PRESET", "ps5_pro"),
            ("VICTORY_BLOB_PACK", "0"),
            ("VICTORY_TDR_PURGE", "0"),
            ("VICTORY_AUTO_DRED", "0"),
            ("VICTORY_STABILITY_FIXES", "0"),
            ("VICTORY_SPIN_FIXES", "0"),
            ("VICTORY_MIP_PACE", "0"),
            ("VICTORY_MIP_HOLD", "0"),
            ("VICTORY_MIP_AHEAD", "0"),
            ("VICTORY_DETILE_GPU_XOR", "0"),
            ("VICTORY_DRAW_RECORDS_80K", "1"),
            ("VICTORY_CONSTANT_HEAP_OVERFLOW", "1"),
            ("VICTORY_STEREO_AUDIO", "1"),
            ("VICTORY_4K_UI_PLANE", "1"),
            ("VICTORY_RESIZABLE_BAR", "off"),
        ];
        assert_eq!(env.len(), expected.len());
        for (var, val) in expected {
            assert_eq!(
                env.get(var).map(String::as_str),
                Some(val),
                "env mismatch for {var}"
            );
        }

        // Verify alternate Choice values for fgEdgeGuard, gpuPacer, consolePreset, rtNearRadius.
        cfg.extra_ini.insert("fgEdgeGuard".into(), "off".into());
        cfg.extra_ini.insert("gpuPacer".into(), "off".into());
        cfg.extra_ini.insert("consolePreset".into(), "series-x".into());
        cfg.extra_ini.insert("rtNearRadius".into(), "600".into());
        let env2 = build_launch_env(&cfg);
        assert_eq!(env2.get("VICTORY_FG_EDGE_GUARD").map(String::as_str), Some("off"));
        assert_eq!(env2.get("VICTORY_GPU_PACER").map(String::as_str), Some("0"));
        assert_eq!(env2.get("VICTORY_CONSOLE_PRESET").map(String::as_str), Some("series_x"));
        assert_eq!(env2.get("VICTORY_RT_NEAR_RADIUS").map(String::as_str), Some("600"));

        cfg.extra_ini.insert("consolePreset".into(), "series-s".into());
        assert_eq!(
            build_launch_env(&cfg)
                .get("VICTORY_CONSOLE_PRESET")
                .map(String::as_str),
            Some("series_s")
        );
    }

    #[test]
    fn new_live_engine_keys_normalize_and_sync_without_leaking_launch_env_keys() {
        assert_eq!(normalize_engine_value("rt_parts_off", "default").as_deref(), Some("default"));
        assert_eq!(normalize_engine_value("rt_parts_off", "no gi + shadows").as_deref(), Some("no gi + shadows"));
        assert!(normalize_engine_value("rt_parts_off", "bogus").is_none());
        for key in ["light_cache", "colour_filter", "occlusion_batch"] {
            assert_eq!(normalize_engine_value(key, "default").as_deref(), Some("default"));
            assert_eq!(normalize_engine_value(key, "on").as_deref(), Some("on"));
            assert_eq!(normalize_engine_value(key, "off").as_deref(), Some("off"));
            assert_eq!(normalize_engine_value(key, "1").as_deref(), Some("on"));
            assert_eq!(normalize_engine_value(key, "0").as_deref(), Some("off"));
            assert!(normalize_engine_value(key, "maybe").is_none());
        }

        let dir = std::env::temp_dir().join(format!("victory-deck-wave-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let paths = DeckPaths {
            victory_home: dir.clone(),
            data_dir: dir.clone(),
            cache_dir: dir.clone(),
            logs_dir: dir.clone(),
            deck_config_path: dir.join("deck.json"),
            settings_ini_path: dir.join("settings.ini"),
            bindings_ini_path: dir.join("bindings.ini"),
            victory_toml_path: dir.join("victory.toml"),
            default_victory_exe: dir.join("victory.exe"),
            rpc_status_path: dir.join("status.json"),
        };
        let mut cfg = DeckConfig::default();
        cfg.extra_ini.insert("rt_parts_off".into(), "no shadows".into());
        cfg.extra_ini.insert("light_cache".into(), "on".into());
        cfg.extra_ini.insert("colour_filter".into(), "on".into());
        cfg.extra_ini.insert("occlusion_batch".into(), "on".into());
        cfg.extra_ini.insert("fastLighting".into(), "on".into());
        cfg.extra_ini.insert("consolePreset".into(), "ps5-pro".into());
        cfg.extra_ini.insert("blobPack".into(), "off".into());

        sync_settings_ini(&paths, &cfg).unwrap();
        let ini = fs::read_to_string(&paths.settings_ini_path).unwrap();
        assert!(ini.contains("rt_parts_off = no shadows"));
        assert!(ini.contains("light_cache = on"));
        assert!(ini.contains("colour_filter = on"));
        assert!(ini.contains("occlusion_batch = on"));
        assert!(!ini.contains("fastLighting"));
        assert!(!ini.contains("consolePreset"));
        assert!(!ini.contains("blobPack"));

        let mut hydrated = DeckConfig::default();
        hydrate_from_ini(&paths, &mut hydrated);
        assert_eq!(hydrated.extra_ini.get("rt_parts_off").map(String::as_str), Some("no shadows"));
        assert_eq!(hydrated.extra_ini.get("light_cache").map(String::as_str), Some("on"));
        assert_eq!(hydrated.extra_ini.get("colour_filter").map(String::as_str), Some("on"));
        assert_eq!(hydrated.extra_ini.get("occlusion_batch").map(String::as_str), Some("on"));

        let _ = fs::remove_dir_all(&dir);
    }
}