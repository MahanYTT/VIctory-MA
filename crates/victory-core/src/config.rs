//! Where the user's files live: each from its environment variable, else
//! `victory.toml`, else the default under `%LOCALAPPDATA%\victory`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::policy::ensure_outside_repo;

#[derive(Debug, Default, Clone)]
pub struct Config {
    /// The user's dump of the title (`VICTORY_GAME_DIR` / `VICTORY_GAME_DIR`).
    pub game_dir: Option<PathBuf>,
    /// Root for all derived data (`VICTORY_CACHE_DIR` / `VICTORY_CACHE_DIR`). Always outside the
    /// repository.
    pub cache_dir: PathBuf,
    /// What titles write and must keep, persistent local storage
    /// (`VICTORY_DATA_DIR` / `VICTORY_DATA_DIR`). Never inside the cache, which may be deleted at
    /// any time.
    pub data_dir: PathBuf,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct TomlPaths {
    game_dir: Option<PathBuf>,
    cache_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
}

impl Config {
    /// Loads configuration from the environment, `victory.toml`, and defaults.
    pub fn load() -> Result<Self> {
        let env_path = |primary: &str, fallback: &str| {
            std::env::var_os(primary)
                .and_then(|v| env_path_value(&v))
                .or_else(|| std::env::var_os(fallback).and_then(|v| env_path_value(&v)))
        };
        let toml = load_victory_toml();
        let env_cache = env_path("VICTORY_CACHE_DIR", "VICTORY_CACHE_DIR").or(toml.cache_dir);
        let env_data = env_path("VICTORY_DATA_DIR", "VICTORY_DATA_DIR").or(toml.data_dir);
        let cache_dir = env_cache.map_or_else(|| default_dir("cache"), Ok)?;
        let data_dir = env_data.map_or_else(|| default_dir("data"), Ok)?;
        let game_dir = env_path("VICTORY_GAME_DIR", "VICTORY_GAME_DIR").or(toml.game_dir);
        Ok(Config { game_dir, cache_dir, data_dir })
    }

    /// Returns `<cache>/<sub>`, creating it, after checking that it is outside the source tree.
    pub fn cache_subdir(&self, sub: &str) -> Result<PathBuf> {
        subdir(&self.cache_dir, sub)
    }

    /// Returns `<data>/<sub>`, creating it, after checking that it is outside the source tree.
    pub fn data_subdir(&self, sub: &str) -> Result<PathBuf> {
        subdir(&self.data_dir, sub)
    }
}

fn load_victory_toml() -> TomlPaths {
    let mut candidates = Vec::new();
    if let Some(p) = std::env::var_os("VICTORY_CONFIG").filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(p));
    }
    candidates.push(PathBuf::from("victory.toml"));
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
        candidates.push(exe_dir.join("victory.toml"));
    }
    for path in candidates {
        if path.is_file()
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            return parse_victory_toml(&text);
        }
    }
    TomlPaths::default()
}

fn parse_victory_toml(text: &str) -> TomlPaths {
    let mut out = TomlPaths::default();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        let Some((key, rhs)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let Some(val) = parse_toml_string(rhs.trim()) else {
            continue;
        };
        if val.is_empty() {
            continue;
        }
        match key {
            "game_dir" => out.game_dir = Some(PathBuf::from(val)),
            "cache_dir" => out.cache_dir = Some(PathBuf::from(val)),
            "data_dir" => out.data_dir = Some(PathBuf::from(val)),
            _ => {}
        }
    }
    out
}

fn parse_toml_string(rhs: &str) -> Option<String> {
    if let Some(rest) = rhs.strip_prefix('\'') {
        let end = rest.find('\'')?;
        return Some(rest[..end].trim().to_owned());
    }
    if let Some(rest) = rhs.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => return Some(out.trim().to_owned()),
                '\\' => {
                    if let Some(next) = chars.next() {
                        match next {
                            'n' => out.push('\n'),
                            'r' => out.push('\r'),
                            't' => out.push('\t'),
                            other => out.push(other),
                        }
                    }
                }
                other => out.push(other),
            }
        }
        return None;
    }
    None
}

fn subdir(root: &Path, sub: &str) -> Result<PathBuf> {
    let dir = root.join(sub);
    ensure_outside_repo(&dir)?;
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// What asked for a pipelines folder other than `<cache>/pipelines`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelinesFrom {
    /// `VICTORY_PIPELINE_CACHE_DIR` / `VICTORY_PIPELINE_CACHE_DIR`.
    Env,
    /// `pipeline_cache_dir` in the title's settings file.
    Settings,
}

/// The pipelines folder asked for and what asked: the environment's
/// (`VICTORY_PIPELINE_CACHE_DIR` / `VICTORY_PIPELINE_CACHE_DIR`) before the settings file's
/// (`pipeline_cache_dir`). An empty value, or `default` in the file, asks
/// for none: `<cache>/pipelines` is then the folder.
pub fn pipelines_override(env: Option<&OsStr>, setting: Option<&str>) -> Option<(PathBuf, PipelinesFrom)> {
    // Surrounding spaces and quotes go, as cmd keeps them (`set X="D:\a b"`);
    // a value that is no Unicode is taken as it is.
    let env = env.map(|v| v.to_str().map_or(v, |s| OsStr::new(unquoted(s))));
    if let Some(dir) = env.filter(|v| !v.is_empty()) {
        return Some((PathBuf::from(dir), PipelinesFrom::Env));
    }
    let dir = setting
        .map(unquoted)
        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("default"))?;
    Some((PathBuf::from(dir), PipelinesFrom::Settings))
}

fn unquoted(value: &str) -> &str {
    value.trim().trim_matches('"').trim()
}

/// Reads environment variable `key` as a path ([`env_path_value`]): surrounding
/// spaces and quotes trimmed, empty treated as unset.
pub fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).and_then(|v| env_path_value(&v))
}

/// An environment value as a path: surrounding spaces and quotes go, as cmd
/// keeps them (`set VICTORY_CACHE_DIR="D:\my cache"`); a value that is no
/// Unicode is taken as it is. Empty after that, as unset.
fn env_path_value(v: &OsStr) -> Option<PathBuf> {
    let v = v.to_str().map_or(v, |s| OsStr::new(unquoted(s)));
    if v.is_empty() { None } else { Some(PathBuf::from(v)) }
}

/// Returns `dir` as an absolute path, creating it, after checking that it is
/// outside the source tree: a cache folder kept elsewhere than under the
/// cache's root.
pub fn cache_dir_at(dir: &Path) -> Result<PathBuf> {
    let dir = std::path::absolute(dir).with_context(|| format!("resolving {}", dir.display()))?;
    ensure_outside_repo(&dir)?;
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// The folder [`default_dir`] is under: `LOCALAPPDATA`, else
/// `XDG_CACHE_HOME`, else `.cache` in `HOME`. A value that is empty or not
/// absolute is as unset (the XDG base directory rule), so the folders are
/// never made relative to whatever folder victory was started in.
fn default_base(
    local: Option<&OsStr>,
    xdg: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    let absolute = |v: Option<&OsStr>| v.map(PathBuf::from).filter(|p| p.is_absolute());
    absolute(local)
        .or_else(|| absolute(xdg))
        .or_else(|| absolute(home).map(|h| h.join(".cache")))
}

fn user_base_dir() -> Option<PathBuf> {
    default_base(
        std::env::var_os("LOCALAPPDATA").as_deref(),
        std::env::var_os("XDG_CACHE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// `%LOCALAPPDATA%/victory` (or `VICTORY_HOME` when set).
pub fn default_home() -> Result<PathBuf> {
    if let Some(home) = std::env::var_os("VICTORY_HOME").and_then(|v| env_path_value(&v)) {
        return Ok(home);
    }
    let base = user_base_dir()
        .context("cannot determine a user directory; set VICTORY_CACHE_DIR and VICTORY_DATA_DIR")?;
    Ok(base.join("victory"))
}

/// `%LOCALAPPDATA%/victory/<name>` (elsewhere the XDG or home cache).
pub fn default_dir(name: &str) -> Result<PathBuf> {
    Ok(default_home()?.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(v: &str) -> Option<&OsStr> {
        Some(OsStr::new(v))
    }

    #[test]
    fn neither_asks_for_no_pipelines_folder() {
        assert_eq!(pipelines_override(None, None), None);
    }

    #[test]
    fn the_environment_names_the_pipelines_folder() {
        assert_eq!(
            pipelines_override(env(r"D:\pso"), None),
            Some((PathBuf::from(r"D:\pso"), PipelinesFrom::Env))
        );
    }

    #[test]
    fn the_settings_file_names_the_pipelines_folder() {
        assert_eq!(
            pipelines_override(None, Some(r"E:\victory\pipelines")),
            Some((PathBuf::from(r"E:\victory\pipelines"), PipelinesFrom::Settings))
        );
    }

    #[test]
    fn the_environment_wins_over_the_settings_file() {
        assert_eq!(
            pipelines_override(env(r"D:\pso"), Some(r"E:\victory\pipelines")),
            Some((PathBuf::from(r"D:\pso"), PipelinesFrom::Env))
        );
    }

    #[test]
    fn an_empty_environment_value_is_as_unset() {
        assert_eq!(pipelines_override(env(""), None), None);
        assert_eq!(
            pipelines_override(env(""), Some(r"E:\victory\pipelines")),
            Some((PathBuf::from(r"E:\victory\pipelines"), PipelinesFrom::Settings))
        );
    }

    #[test]
    fn default_or_nothing_in_the_settings_file_is_as_unset() {
        for nothing in ["", "   ", "default", "Default", " default ", "\"\""] {
            assert_eq!(pipelines_override(None, Some(nothing)), None, "{nothing:?}");
        }
        assert_eq!(
            pipelines_override(env(r"D:\pso"), Some("default")),
            Some((PathBuf::from(r"D:\pso"), PipelinesFrom::Env))
        );
    }

    #[test]
    fn the_settings_file_value_is_trimmed_and_unquoted() {
        assert_eq!(
            pipelines_override(None, Some("  \"E:\\my cache\\pipelines\" ")),
            Some((PathBuf::from(r"E:\my cache\pipelines"), PipelinesFrom::Settings))
        );
    }

    /// cmd keeps the quotes of `set VICTORY_PIPELINE_CACHE_DIR="D:\my pso"` and
    /// the space before `&&`; the variable is read as the file's value is.
    #[test]
    fn the_environment_value_is_trimmed_and_unquoted() {
        for value in ["\"D:\\my pso\"", "D:\\my pso ", " \"D:\\my pso\" "] {
            assert_eq!(
                pipelines_override(env(value), None),
                Some((PathBuf::from(r"D:\my pso"), PipelinesFrom::Env)),
                "{value:?}"
            );
        }
        // Quotes alone are as unset.
        assert_eq!(pipelines_override(env("\"\""), None), None);
    }

    /// A plain, unquoted value passes through byte-identical.
    #[test]
    fn a_plain_environment_value_is_taken_as_it_is() {
        assert_eq!(env_path_value(OsStr::new(r"D:\pso")), Some(PathBuf::from(r"D:\pso")));
    }

    /// cmd keeps the quotes of `set VICTORY_CACHE_DIR="D:\my pso"`; the value is
    /// read as `pipelines_override` reads it, and quotes alone are as unset.
    #[test]
    fn an_environment_path_value_is_trimmed_and_unquoted() {
        assert_eq!(
            env_path_value(OsStr::new("\"D:\\my pso\"")),
            Some(PathBuf::from(r"D:\my pso"))
        );
        assert_eq!(env_path_value(OsStr::new("\"\"")), None);
    }

    /// A folder of this test's own under the system's temporary folder.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("victory-core-config-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_cache_folder_elsewhere_is_created_and_absolute() {
        let root = scratch("made");
        let made = cache_dir_at(&root.join("a").join("pipelines")).expect("a folder under the temporary folder");
        assert!(made.is_absolute());
        assert!(made.is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_cache_folder_that_cannot_be_made_is_refused() {
        let root = scratch("refused");
        std::fs::create_dir_all(&root).expect("the scratch folder");
        let file = root.join("a-file");
        std::fs::write(&file, b"").expect("the scratch file");
        assert!(cache_dir_at(&file.join("pipelines")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_cache_folder_inside_the_source_tree_is_refused() {
        let inside = Path::new(env!("CARGO_MANIFEST_DIR")).join("pipelines-never-made");
        assert!(cache_dir_at(&inside).is_err());
        assert!(!inside.exists());
    }
}
