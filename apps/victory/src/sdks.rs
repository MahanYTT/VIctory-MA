//! SDK downloaders (`get-dlss`, `get-fsr`, `get-d3d12`, `get-mfg`), shader
//! cache maintenance (`clear-shaders`), `preload`, and legacy launcher CLI
//! flag translation for seamless compatibility with `MA Studios Launcher`.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

#[cfg(windows)]
const FETCH_NVIDIA: &str = include_str!("sdks/get-nvidia-sdks.ps1");
#[cfg(windows)]
const FETCH_AMD: &str = include_str!("sdks/get-amd-fsr.ps1");
#[cfg(windows)]
const FETCH_D3D12: &str = include_str!("sdks/get-d3d12.ps1");
#[cfg(windows)]
const FETCH_MFG: &str = include_str!("sdks/get-mfg-unlocker.ps1");

#[cfg(windows)]
fn run_embedded_ps1(name: &str, script: &str, to: &Path) -> Result<()> {
    let temp_dir = std::env::temp_dir().join(format!("victory-sdk-{}", std::process::id()));
    std::fs::create_dir_all(&temp_dir)
        .with_context(|| format!("creating temp folder {}", temp_dir.display()))?;
    let script_path = temp_dir.join(name);
    std::fs::write(&script_path, script)
        .with_context(|| format!("writing {}", script_path.display()))?;
    let status = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script_path)
        .arg("-To")
        .arg(to)
        .status()
        .context("launching powershell.exe for SDK fetch")?;
    let _ = std::fs::remove_file(&script_path);
    let _ = std::fs::remove_dir(&temp_dir);
    if !status.success() {
        bail!("{name} exited with {status}");
    }
    Ok(())
}

#[cfg(windows)]
pub fn get_dlss() -> Result<()> {
    let home = victory_core::config::default_home()?;
    let to = home.join("nvidia-sdk");
    run_embedded_ps1("get-nvidia-sdks.ps1", FETCH_NVIDIA, &to)
}

#[cfg(windows)]
pub fn get_fsr() -> Result<()> {
    let home = victory_core::config::default_home()?;
    let to = home.join("amd-fidelityfx");
    run_embedded_ps1("get-amd-fsr.ps1", FETCH_AMD, &to)
}

#[cfg(windows)]
pub fn spawn_background_get_fsr() {
    let _ = std::thread::Builder::new()
        .name("victory-fetch-fsr".to_owned())
        .spawn(|| {
            tracing::info!("FSR: fetching AMD FidelityFX SDK v2.4.0 into %LOCALAPPDATA%\\victory\\amd-fidelityfx in the background...");
            match get_fsr() {
                Ok(()) => tracing::info!("FSR: AMD FidelityFX SDK v2.4.0 fetched and ready"),
                Err(e) => tracing::warn!(error = %e, "FSR: background AMD FidelityFX SDK fetch failed"),
            }
        });
}

#[cfg(windows)]
pub fn get_d3d12_to(to: &Path) -> Result<()> {
    run_embedded_ps1("get-d3d12.ps1", FETCH_D3D12, to)
}

#[cfg(windows)]
pub fn get_d3d12() -> Result<()> {
    let exe = std::env::current_exe().context("locating current executable")?;
    let exe_dir = exe.parent().context("executable has no parent folder")?;
    let to = exe_dir.join("D3D12");
    get_d3d12_to(&to)?;
    // When invoked from the launcher's RuntimeVault (`.vault\bin\dxhost64.exe`)
    // with CWD set to the game directory, mirror `D3D12\D3D12Core.dll` into CWD
    // too so standalone launches and vault checks both see it immediately.
    if let Ok(cwd) = std::env::current_dir()
        && cwd != exe_dir
        && cwd.join("game_scarlett_master.exe").is_file()
    {
        let cwd_d3d12 = cwd.join("D3D12");
        if std::fs::create_dir_all(&cwd_d3d12).is_ok() {
            for file in ["D3D12Core.dll", "d3d12SDKLayers.dll", "microsoft-d3d12-license.txt"] {
                let src = to.join(file);
                if src.is_file() {
                    let _ = std::fs::copy(&src, cwd_d3d12.join(file));
                }
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn get_mfg() -> Result<()> {
    let home = victory_core::config::default_home()?;
    let to = home.join("mfg-unlocker");
    run_embedded_ps1("get-mfg-unlocker.ps1", FETCH_MFG, &to)
}

fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut bytes = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            bytes = bytes.saturating_add(dir_size(&p));
        } else if let Ok(meta) = entry.metadata() {
            bytes = bytes.saturating_add(meta.len());
        }
    }
    bytes
}

fn is_compiled_pipeline_artifact(name: &str) -> bool {
    name == "adapters"
        || name == "warm-done.txt"
        || name == "warm-bad.txt"
        || name.starts_with("blobs-")
        || name.starts_with("host-pipelines.")
}

pub fn clear_shaders() -> Result<()> {
    let cfg = victory_core::Config::load()?;
    let mut freed = 0u64;
    let shaders = cfg.cache_dir.join("shaders");
    if shaders.is_dir() {
        freed = freed.saturating_add(dir_size(&shaders));
        std::fs::remove_dir_all(&shaders).with_context(|| {
            format!(
                "clearing {} (close the running game first)",
                shaders.display()
            )
        })?;
    }
    let pipelines = cfg.cache_dir.join("pipelines");
    if pipelines.is_dir() {
        for entry in std::fs::read_dir(&pipelines)
            .with_context(|| format!("reading {}", pipelines.display()))?
        {
            let entry = entry?;
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if !is_compiled_pipeline_artifact(name) {
                continue;
            }
            let p = entry.path();
            if p.is_dir() {
                freed = freed.saturating_add(dir_size(&p));
                std::fs::remove_dir_all(&p)
                    .with_context(|| format!("clearing {}", p.display()))?;
            } else {
                if let Ok(meta) = entry.metadata() {
                    freed = freed.saturating_add(meta.len());
                }
                std::fs::remove_file(&p)
                    .with_context(|| format!("removing {}", p.display()))?;
            }
        }
    }
    println!(
        "Shader cache cleared: {:.1} MB freed. Shaders and pipelines will rebuild cleanly on play or preload.",
        freed as f64 / (1024.0 * 1024.0)
    );
    Ok(())
}

pub fn preload(paths: Vec<PathBuf>, jobs: Option<usize>) -> Result<()> {
    let targets = if paths.is_empty() {
        let exe = crate::find_game_exe(None)?;
        let dir = exe
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        vec![dir]
    } else {
        paths
    };
    println!("Preloading shaders and host pipelines...");
    crate::translate::run(targets, false, true, false, jobs.filter(|&n| n > 0))?;
    println!("Shaders preloaded.");
    Ok(())
}

/// Maps legacy `MA Studios Launcher` `play` CLI flags (`--res`, `--dlss`,
/// `--upscaler`, `--fg-type`, `--framegen`, `--fps`) to `VICTORY_*` process
/// environment variables when not already set in the environment.
#[derive(Default, Debug, Clone)]
pub struct LegacyPlayFlags {
    pub res: Option<String>,
    pub dlss: Option<String>,
    pub upscaler: Option<String>,
    pub fg_type: Option<String>,
    pub framegen: Option<u32>,
    pub fps: Option<u32>,
    pub native_mouse: bool,
}

pub fn map_legacy_resolution(res: &str) -> Option<&'static str> {
    match res.trim().to_ascii_lowercase().as_str() {
        "4k" | "2160" | "2160p" | "3840x2160" => Some("3840x2160"),
        "5120x1440" => Some("5120x1440"),
        "3440x1440" => Some("3440x1440"),
        "1440" | "1440p" | "2560x1440" => Some("2560x1440"),
        "1080" | "1080p" | "1080to1440" | "1920x1080" => Some("1920x1080"),
        "936" | "936p" | "1664x936" => Some("1664x936"),
        "720" | "720p" | "626" | "540" | "360" | "1280x720" => Some("1280x720"),
        _ => None,
    }
}

pub fn map_legacy_upscaler_mode(dlss: &str) -> Option<&'static str> {
    match dlss.trim().to_ascii_lowercase().as_str() {
        "dlaa" | "native" => Some("native"),
        "ultraquality" | "ultra quality" | "ultra_quality" => Some("ultra quality"),
        "quality" => Some("quality"),
        "balanced" => Some("balanced"),
        "performance" => Some("performance"),
        "ultraperformance" | "ultra performance" | "ultra_performance" => Some("ultra performance"),
        _ => None,
    }
}

fn set_env_if_unset(primary: &'static str, fallback: &'static str, val: &str) {
    if std::env::var_os(primary).is_none() && std::env::var_os(fallback).is_none() {
        // SAFETY: called once on the main thread during CLI startup before any worker thread spawns.
        unsafe { std::env::set_var(primary, val) };
        victory_hle::settings::set_by_menu(primary);
    }
}

pub fn apply_legacy_play_flags(flags: &LegacyPlayFlags) {
    let _ = flags.native_mouse;
    if let Some(res) = flags.res.as_deref().and_then(map_legacy_resolution) {
        set_env_if_unset("VICTORY_RESOLUTION", "VICTORY_RESOLUTION", res);
    }
    let fg_is_fsr4 = flags
        .fg_type
        .as_deref()
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("fsr4"));

    if let Some(up) = flags.upscaler.as_deref() {
        match up.trim().to_ascii_lowercase().as_str() {
            "off" | "dlss" | "fsr" | "dittosr" => {
                set_env_if_unset("VICTORY_UPSCALER", "VICTORY_UPSCALER", &up.trim().to_ascii_lowercase());
            }
            _ => {}
        }
    } else if fg_is_fsr4 {
        set_env_if_unset("VICTORY_UPSCALER", "VICTORY_UPSCALER", "fsr");
    } else if let Some(dlss) = flags.dlss.as_deref()
        && dlss.trim().eq_ignore_ascii_case("off")
    {
        set_env_if_unset("VICTORY_UPSCALER", "VICTORY_UPSCALER", "off");
    }

    if let Some(dlss) = flags.dlss.as_deref()
        && let Some(scale) = map_legacy_upscaler_mode(dlss)
    {
        set_env_if_unset("VICTORY_UPSCALER_SCALE", "VICTORY_UPSCALER_SCALE", scale);
    }

    if let Some(fg_type) = flags.fg_type.as_deref() {
        let mapped = match fg_type.trim().to_ascii_lowercase().as_str() {
            "dlss" => Some("dlss"),
            "fsr" | "fsr4" => Some("fsr"),
            "mvfg" => Some("mvfg"),
            "ditto" | "dittosr" => Some("ditto"),
            _ => None,
        };
        if let Some(generator) = mapped {
            set_env_if_unset("VICTORY_FRAME_GENERATOR", "VICTORY_FRAME_GENERATOR", generator);
        }
    }

    if let Some(mult) = flags.framegen {
        let val = match mult {
            0 | 1 => Some("0"),
            2 => Some("2x"),
            3 => Some("3x"),
            4 => Some("4x"),
            5 => Some("5x"),
            6 => Some("6x"),
            _ => None,
        };
        if let Some(v) = val {
            set_env_if_unset("VICTORY_FRAME_GENERATION", "VICTORY_FRAME_GENERATION", v);
        }
    }

    if let Some(fps) = flags.fps
        && matches!(fps, 30 | 40 | 60)
    {
        let text = fps.to_string();
        set_env_if_unset("VICTORY_FRAME_RATE", "VICTORY_FRAME_RATE", &text);
    }
}

#[cfg(test)]
mod tests {
    use super::{is_compiled_pipeline_artifact, map_legacy_resolution, map_legacy_upscaler_mode};

    #[test]
    fn legacy_launcher_resolutions_and_upscaler_modes_map_cleanly() {
        assert_eq!(map_legacy_resolution("1440"), Some("2560x1440"));
        assert_eq!(map_legacy_resolution("1080to1440"), Some("1920x1080"));
        assert_eq!(map_legacy_resolution("4k"), Some("3840x2160"));
        assert_eq!(map_legacy_resolution("3440x1440"), Some("3440x1440"));
        assert_eq!(map_legacy_resolution("720"), Some("1280x720"));
        assert_eq!(map_legacy_upscaler_mode("dlaa"), Some("native"));
        assert_eq!(map_legacy_upscaler_mode("ultraperformance"), Some("ultra performance"));
        assert_eq!(map_legacy_upscaler_mode("ultraquality"), Some("ultra quality"));
        assert_eq!(map_legacy_upscaler_mode("quality"), Some("quality"));
    }

    #[test]
    fn clear_shaders_filter_preserves_pipeline_book() {
        assert!(is_compiled_pipeline_artifact("blobs-windows-v1-abc"));
        assert!(is_compiled_pipeline_artifact("adapters"));
        assert!(is_compiled_pipeline_artifact("warm-done.txt"));
        assert!(!is_compiled_pipeline_artifact("known-pipelines.bin"));
        assert!(!is_compiled_pipeline_artifact("known-shaders.bin"));
        assert!(!is_compiled_pipeline_artifact("drawn-pipelines.txt"));
    }
}
