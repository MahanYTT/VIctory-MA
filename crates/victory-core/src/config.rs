//! Where the user's files live: each from its environment variable, else
//! `victory.toml`, else the default under `%LOCALAPPDATA%/victory`.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::policy::ensure_outside_repo;

#[derive(Debug, Default, Clone)]
pub struct Config {
    /// The user's dump of the title (`VICTORY_GAME_DIR`).
    pub game_dir: Option<PathBuf>,
    /// Root for all derived data (`VICTORY_CACHE_DIR`). Always outside the
    /// repository.
    pub cache_dir: PathBuf,
    /// What titles write and must keep, persistent local storage
    /// (`VICTORY_DATA_DIR`). Never inside the cache, which may be deleted at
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
        let env_path = |k: &str| std::env::var_os(k).and_then(|v| env_path_value(&v));
        let toml = load_victory_toml();
        let cache_dir = env_path("VICTORY_CACHE_DIR")
            .or(toml.cache_dir)
            .map_or_else(|| default_dir("cache"), Ok)?;
        let data_dir = env_path("VICTORY_DATA_DIR")
            .or(toml.data_dir)
            .map_or_else(|| default_dir("data"), Ok)?;
        let game_dir = env_path("VICTORY_GAME_DIR").or(toml.game_dir);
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

fn unquoted(value: &str) -> &str {
    value.trim().trim_matches('"').trim()
}

fn env_path_value(v: &OsStr) -> Option<PathBuf> {
    let v = v.to_str().map_or(v, |s| OsStr::new(unquoted(s)));
    if v.is_empty() { None } else { Some(PathBuf::from(v)) }
}

fn load_victory_toml() -> TomlPaths {
    let mut candidates = Vec::new();
    if let Some(p) = std::env::var_os("VICTORY_CONFIG").and_then(|v| env_path_value(&v)) {
        candidates.push(p);
    }
    candidates.push(PathBuf::from("victory.toml"));
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
        candidates.push(exe_dir.join("victory.toml"));
    }
    if let Ok(home) = default_home() {
        candidates.push(home.join("victory.toml"));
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

/// The user's VIctory-MA home directory (`VICTORY_HOME`, else `%LOCALAPPDATA%/victory`).
pub fn default_home() -> Result<PathBuf> {
    if let Some(home) = std::env::var_os("VICTORY_HOME").and_then(|v| env_path_value(&v)) {
        return Ok(home);
    }
    default_home_from(|key| std::env::var_os(key))
}

/// `%LOCALAPPDATA%/victory/<name>` (or `<VICTORY_HOME>/<name>` when set).
/// Never auto-picks a `data/` or `cache/` folder beside the executable, since
/// dropping `victory.exe` into a title directory that already has a `data/`
/// asset folder would silently divert saves and settings away from the user's
/// profile directory.
fn default_dir(name: &str) -> Result<PathBuf> {
    Ok(default_home()?.join(name))
}

fn default_home_from(var: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    // An empty base would put user data in the current working directory.
    let var = |key| var(key).filter(|value| !value.is_empty());
    let base = var("LOCALAPPDATA")
        .or_else(|| var("XDG_CACHE_HOME"))
        .map(PathBuf::from)
        .or_else(|| var("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .context("cannot determine a user directory; set VICTORY_CACHE_DIR and VICTORY_DATA_DIR")?;
    Ok(base.join("victory"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(vars: &[(&str, &str)]) -> Option<PathBuf> {
        let var = |k: &str| {
            vars.iter()
                .find(|(name, _)| *name == k)
                .map(|(_, v)| OsString::from(v))
        };
        default_home_from(var).ok().map(|h| h.join("cache"))
    }

    #[test]
    fn the_default_directory_is_the_first_base_that_is_set() {
        let all = [
            ("HOME", "/home/u"),
            ("XDG_CACHE_HOME", "/xdg"),
            ("LOCALAPPDATA", "/local"),
        ];
        assert_eq!(
            dir(&all).unwrap(),
            Path::new("/local").join("victory").join("cache")
        );
        assert_eq!(
            dir(&all[..2]).unwrap(),
            Path::new("/xdg").join("victory").join("cache")
        );
        assert_eq!(
            dir(&all[..1]).unwrap(),
            Path::new("/home/u")
                .join(".cache")
                .join("victory")
                .join("cache")
        );
        assert_eq!(dir(&[]), None);
    }

    #[test]
    fn an_empty_base_is_read_as_unset() {
        // An empty value would otherwise make the directory relative to
        // wherever the program was started.
        assert_eq!(
            dir(&[
                ("LOCALAPPDATA", ""),
                ("XDG_CACHE_HOME", ""),
                ("HOME", "/home/u")
            ])
            .unwrap(),
            Path::new("/home/u")
                .join(".cache")
                .join("victory")
                .join("cache")
        );
        assert_eq!(dir(&[("XDG_CACHE_HOME", "")]), None);
        assert_eq!(dir(&[("HOME", "")]), None);
    }

    #[test]
    fn parses_victory_toml_paths() {
        let parsed = parse_victory_toml(
            "# comment\n\
             game_dir = 'D:\\Games\\Title'\n\
             data_dir = \"C:\\\\Users\\\\player\\\\victory\\\\data\"\n\
             cache_dir = 'E:\\Cache'\n",
        );
        assert_eq!(parsed.game_dir.as_deref(), Some(Path::new(r"D:\Games\Title")));
        assert_eq!(
            parsed.data_dir.as_deref(),
            Some(Path::new(r"C:\Users\player\victory\data"))
        );
        assert_eq!(parsed.cache_dir.as_deref(), Some(Path::new(r"E:\Cache")));
    }

    #[test]
    fn default_data_dir_always_stays_under_default_home() {
        let home = default_home().unwrap();
        assert_eq!(default_dir("data").unwrap(), home.join("data"));
        assert_eq!(default_dir("cache").unwrap(), home.join("cache"));
    }
}
