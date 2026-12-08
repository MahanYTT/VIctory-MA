//! Where the user's files live: each from its environment variable, else
//! `victory.toml`, else the default under `%LOCALAPPDATA%\victory`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Once;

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
        if env_cache.is_none() || env_data.is_none() {
            migrate_legacy_once();
        }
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

fn migrate_legacy_once() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let Some(base) = user_base_dir() else {
            return;
        };
        let legacy = base.join("victory");
        let victory = base.join("victory");
        migrate_legacy_roots(&legacy, &victory);
    });
}

/// Seamless migration from `%LOCALAPPDATA%\victory` to `%LOCALAPPDATA%\victory`:
/// copies missing files under `data` (such as `data\7952987A\{saves,storage,settings.ini,menu_style.ini}`)
/// and moves or copies missing cache entries under `cache\{pipelines,shaders,dstorage,images}`.
fn migrate_legacy_roots(legacy_root: &Path, victory_root: &Path) {
    if !legacy_root.is_dir() {
        return;
    }
    let legacy_data = legacy_root.join("data");
    if legacy_data.is_dir() {
        let victory_data = victory_root.join("data");
        copy_missing_tree(&legacy_data, &victory_data);
    }
    let legacy_cache = legacy_root.join("cache");
    if legacy_cache.is_dir() {
        let victory_cache = victory_root.join("cache");
        for sub in ["pipelines", "shaders", "dstorage", "images"] {
            let src = legacy_cache.join(sub);
            if src.exists() {
                migrate_cache_tree(&src, &victory_cache.join(sub));
            }
        }
    }
}

fn copy_missing_tree(src: &Path, dst: &Path) {
    if src.is_dir() {
        let _ = std::fs::create_dir_all(dst);
        let Ok(entries) = std::fs::read_dir(src) else {
            return;
        };
        for entry in entries.flatten() {
            let src_path = entry.path();
            let dst_path = dst.join(entry.file_name());
            if src_path.is_dir() {
                copy_missing_tree(&src_path, &dst_path);
            } else if src_path.is_file() && !dst_path.exists() {
                let _ = std::fs::copy(&src_path, &dst_path);
            }
        }
    } else if src.is_file() && !dst.exists() {
        if let Some(parent) = dst.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::copy(src, dst);
    }
}

fn migrate_cache_tree(src: &Path, dst: &Path) {
    if !dst.exists() {
        if let Some(parent) = dst.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::rename(src, dst).is_ok() {
            return;
        }
        copy_missing_tree(src, dst);
        return;
    }
    if src.is_dir() && dst.is_dir() {
        let Ok(entries) = std::fs::read_dir(src) else {
            return;
        };
        for entry in entries.flatten() {
            migrate_cache_tree(&entry.path(), &dst.join(entry.file_name()));
        }
    }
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

fn user_base_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("XDG_CACHE_HOME"))
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
}

/// `%LOCALAPPDATA%/victory` (or `VICTORY_HOME` when set).
pub fn default_home() -> Result<PathBuf> {
    if let Some(home) = std::env::var_os("VICTORY_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home));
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
