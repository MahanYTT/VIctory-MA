//! Lossless atomic persistence for `deck.json`, `settings.ini`,
//! `bindings.ini`, and `victory.toml`. Unknown keys and comments are
//! always preserved so newer `victory.exe` builds never lose options.

use deck_core::{DeckConfig, DeckError};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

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

        Self {
            victory_home: victory_home.clone(),
            settings_ini_path: data_dir.join("settings.ini"),
            bindings_ini_path: data_dir.join("bindings.ini"),
            victory_toml_path: victory_home.join("victory.toml"),
            default_victory_exe: victory_home.join("bin").join("victory.exe"),
            rpc_status_path: victory_home.join("rpc").join("status.json"),
            deck_config_path: deck_dir.join("deck.json"),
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

pub fn atomic_write(path: &Path, contents: &str) -> Result<(), DeckError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp.victory-deck");
    fs::write(&tmp, contents.as_bytes())?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn load_config(paths: &DeckPaths) -> DeckConfig {
    let Ok(raw) = fs::read_to_string(&paths.deck_config_path) else {
        return DeckConfig::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_config(paths: &DeckPaths, cfg: &DeckConfig) -> Result<(), DeckError> {
    let json = serde_json::to_string_pretty(cfg)
        .map_err(|e| DeckError::Parse(format!("serializing deck.json: {e}")))?;
    atomic_write(&paths.deck_config_path, &json)?;
    sync_settings_ini(paths, cfg)?;
    sync_bindings_ini(paths, cfg)?;
    sync_victory_toml(paths, cfg)?;
    Ok(())
}

/// Patch-writes key=value pairs into an INI file without deleting comments
/// or unknown keys that belong to newer `victory.exe` releases.
pub fn patch_ini(existing: &str, updates: &BTreeMap<String, String>) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut lines: Vec<String> = Vec::new();

    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') || trimmed.starts_with('[') {
            lines.push(line.to_string());
            continue;
        }
        if let Some((k, _)) = line.split_once('=') {
            let key = k.trim();
            if let Some(new_val) = updates.get(key) {
                lines.push(format!("{key} = {new_val}"));
                seen.insert(key.to_string());
                continue;
            }
        }
        lines.push(line.to_string());
    }

    for (k, v) in updates {
        if !seen.contains(k) {
            lines.push(format!("{k} = {v}"));
        }
    }

    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn sync_settings_ini(paths: &DeckPaths, cfg: &DeckConfig) -> Result<(), DeckError> {
    let target = cfg
        .data_dir
        .as_ref()
        .map(|d| d.join("settings.ini"))
        .unwrap_or_else(|| paths.settings_ini_path.clone());
    let existing = fs::read_to_string(&target).unwrap_or_default();

    let mut map = cfg.extra_ini.clone();
    map.insert("console".into(), cfg.console.cli_value().into());
    map.insert("upscaler".into(), cfg.upscaler.ini_value().into());
    map.insert("upscaler_mode".into(), cfg.upscaler_mode.ini_value().into());
    map.insert(
        "frame_generation".into(),
        if cfg.frame_gen_mult <= 1 {
            "off".into()
        } else {
            format!("{}x", cfg.frame_gen_mult)
        },
    );
    map.insert(
        "resolution".into(),
        format!("{}x{}", cfg.output_width, cfg.output_height),
    );
    map.insert("draw_scale".into(), format!("{}%", cfg.draw_scale_pct));
    map.insert("crowd_density".into(), format!("{}%", cfg.crowd_density_pct));
    map.insert(
        "traffic_density".into(),
        format!("{}%", cfg.traffic_density_pct),
    );
    map.insert("texture_detail".into(), cfg.texture_detail_drop.to_string());
    map.insert(
        "dsLightbar".into(),
        format!(
            "#{:02x}{:02x}{:02x}",
            cfg.dualsense_color[0], cfg.dualsense_color[1], cfg.dualsense_color[2]
        ),
    );
    map.insert("rain_fix".into(), if cfg.rain_fix { "on" } else { "off" }.into());
    map.insert(
        "weather_fix".into(),
        if cfg.weather_fix { "on" } else { "off" }.into(),
    );
    map.insert(
        "skip_intro".into(),
        if cfg.skip_intro { "on" } else { "off" }.into(),
    );

    atomic_write(&target, &patch_ini(&existing, &map))
}

fn sync_bindings_ini(paths: &DeckPaths, cfg: &DeckConfig) -> Result<(), DeckError> {
    let target = cfg
        .bindings_path
        .clone()
        .unwrap_or_else(|| paths.bindings_ini_path.clone());
    let existing = fs::read_to_string(&target).unwrap_or_default();
    atomic_write(&target, &patch_ini(&existing, &cfg.keybinds))
}

fn sync_victory_toml(paths: &DeckPaths, cfg: &DeckConfig) -> Result<(), DeckError> {
    let mut lines = vec![
        "# Generated by VIctory-MA Deck (preserves external dump paths only)".to_string(),
        "[paths]".to_string(),
    ];
    if let Some(ref game_dir) = cfg.game_dir {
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
    atomic_write(&paths.victory_toml_path, &lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_ini_preserves_comments_and_unknown_keys() {
        let original = "# engine header\nfuture_flag = keep_me\nconsole = series-x\n";
        let mut updates = BTreeMap::new();
        updates.insert("console".into(), "series-s".into());
        updates.insert("rain_fix".into(), "on".into());
        let patched = patch_ini(original, &updates);
        assert!(patched.contains("# engine header"));
        assert!(patched.contains("future_flag = keep_me"));
        assert!(patched.contains("console = series-s"));
        assert!(patched.contains("rain_fix = on"));
    }
}
