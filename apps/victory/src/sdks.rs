//! Embedded runtime/SDK fetchers (`get-dlss`, `get-fsr`, `get-d3d12`, `get-mfg`, `get-vise`),
//! automatic runtime path discovery (`%LOCALAPPDATA%\victory\{D3D12,nvidia-sdk,amd-fidelityfx,vise}`),
//! `clear-shaders`, and `victory play` helpers.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

const GET_NVIDIA_SDKS_PS1: &str = include_str!("sdks/get-nvidia-sdks.ps1");
const GET_AMD_FSR_PS1: &str = include_str!("sdks/get-amd-fsr.ps1");
const GET_D3D12_PS1: &str = include_str!("sdks/get-d3d12.ps1");
const GET_MFG_UNLOCKER_PS1: &str = include_str!("sdks/get-mfg-unlocker.ps1");
const GET_VISE_PS1: &str = include_str!("sdks/get-vise.ps1");

fn auto_fetch_disabled() -> bool {
    crate::agility::on_wine()
        || std::env::var_os("VICTORY_NO_AUTO_FETCH").is_some_and(|v| v == "1")
}

fn run_embedded_ps1(name: &str, script: &str, args: &[(&str, &str)]) -> Result<()> {
    let tmp = std::env::temp_dir().join(format!("victory-sdk-{name}-{}.ps1", std::process::id()));
    std::fs::write(&tmp, script).with_context(|| format!("writing {}", tmp.display()))?;
    let mut cmd = Command::new("powershell");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&tmp);
    for (flag, value) in args {
        cmd.arg(flag).arg(value);
    }
    let status = cmd
        .status()
        .with_context(|| format!("starting powershell for {name}"))?;
    let _ = std::fs::remove_file(&tmp);
    if !status.success() {
        bail!("{name} failed with exit code {}", status.code().unwrap_or(-1));
    }
    Ok(())
}

pub fn get_dlss() -> Result<()> {
    let home = victory_core::config::default_home()?;
    let dest = home.join("nvidia-sdk");
    let dest_s = dest.to_string_lossy().into_owned();
    run_embedded_ps1("get-nvidia-sdks", GET_NVIDIA_SDKS_PS1, &[("-To", &dest_s)])
}

pub fn get_fsr() -> Result<()> {
    let home = victory_core::config::default_home()?;
    let dest = home.join("amd-fidelityfx");
    let dest_s = dest.to_string_lossy().into_owned();
    run_embedded_ps1("get-amd-fsr", GET_AMD_FSR_PS1, &[("-To", &dest_s)])
}

pub fn get_d3d12_to(to: &Path) -> Result<()> {
    let dest_s = to.to_string_lossy().into_owned();
    run_embedded_ps1("get-d3d12", GET_D3D12_PS1, &[("-To", &dest_s)])
}

pub fn get_d3d12() -> Result<()> {
    let exe = std::env::current_exe().context("locating victory.exe")?;
    let dest = exe
        .parent()
        .context("victory.exe has no parent directory")?
        .join("D3D12");
    get_d3d12_to(&dest)
}

pub fn get_mfg() -> Result<()> {
    let home = victory_core::config::default_home()?;
    let dest = home.join("mfg-unlocker");
    let dest_s = dest.to_string_lossy().into_owned();
    run_embedded_ps1("get-mfg-unlocker", GET_MFG_UNLOCKER_PS1, &[("-To", &dest_s)])
}

pub fn get_vise_to(to: &Path) -> Result<()> {
    let dest_s = to.to_string_lossy().into_owned();
    run_embedded_ps1("get-vise", GET_VISE_PS1, &[("-To", &dest_s)])
}

pub fn get_vise() -> Result<()> {
    let dest = crate::vise::managed_dir()?;
    get_vise_to(&dest)
}

pub fn clear_shaders() -> Result<()> {
    let cfg = victory_core::Config::load()?;
    for sub in ["shaders", "pipelines"] {
        let dir = cfg.cache_dir.join(sub);
        if dir.exists() {
            victory_core::ensure_outside_repo(&dir)?;
            std::fs::remove_dir_all(&dir)
                .with_context(|| format!("removing {}", dir.display()))?;
            println!("cleared {}", dir.display());
        } else {
            println!("already clean: {}", dir.display());
        }
    }
    Ok(())
}

fn find_dir_with(candidates: &[PathBuf], marker: &str) -> Option<PathBuf> {
    candidates.iter().find(|d| d.join(marker).is_file()).cloned()
}

fn find_dir_with_any(candidates: &[PathBuf], markers: &[&str]) -> Option<PathBuf> {
    candidates
        .iter()
        .find(|d| markers.iter().any(|m| d.join(m).is_file()))
        .cloned()
}

fn find_single_dll(candidates: &[PathBuf]) -> Option<PathBuf> {
    for dir in candidates {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut found = None;
        let mut count = 0usize;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
            {
                found = Some(path);
                count += 1;
                if count > 1 {
                    break;
                }
            }
        }
        if count == 1 {
            return found;
        }
    }
    None
}

/// Populates `VICTORY_DLSS_PATH`, `VICTORY_STREAMLINE_DIR`, `VICTORY_FSR_PATH`,
/// `VICTORY_XESS_PATH`, and `VICTORY_MFG_UNLOCKER` from `VICTORY_HOME` (else
/// `%LOCALAPPDATA%\victory`) or folders beside `victory.exe` / title exe when
/// the user did not explicitly set them, so standalone `victory.exe` discovers
/// installed NVIDIA Streamline/DLSS, AMD FidelityFX, Intel XeSS, and MFG Unlocker
/// runtimes automatically.
pub fn auto_wire_runtime_paths(title_dir: &Path) {
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    let home = victory_core::config::default_home().ok();

    let mut nv_candidates = Vec::new();
    let mut fsr_candidates = Vec::new();
    let mut xess_candidates = Vec::new();
    let mut mfg_candidates = Vec::new();
    if let Some(d) = &exe_dir {
        nv_candidates.push(d.join("nvidia-sdk").join("Streamline").join("bin").join("x64"));
        nv_candidates.push(d.join("streamline"));
        nv_candidates.push(d.join("dlss"));
        nv_candidates.push(d.clone());
        fsr_candidates.push(d.join("amd-fidelityfx"));
        fsr_candidates.push(d.join("fsr"));
        fsr_candidates.push(d.clone());
        xess_candidates.push(d.join("xess"));
        xess_candidates.push(d.clone());
        mfg_candidates.push(d.join("mfg-unlocker"));
    }
    if let Some(h) = &home {
        nv_candidates.push(h.join("nvidia-sdk").join("Streamline").join("bin").join("x64"));
        nv_candidates.push(h.join("nvidia-sdk"));
        fsr_candidates.push(h.join("amd-fidelityfx"));
        xess_candidates.push(h.join("xess"));
        mfg_candidates.push(h.join("mfg-unlocker"));
    }
    nv_candidates.push(title_dir.join("nvidia-sdk").join("Streamline").join("bin").join("x64"));
    fsr_candidates.push(title_dir.join("amd-fidelityfx"));

    if std::env::var_os("VICTORY_STREAMLINE_DIR").is_none_or(|v| v.is_empty())
        && let Some(dir) = find_dir_with(&nv_candidates, "sl.interposer.dll")
    {
        // SAFETY: runs single-threaded at startup before title or GPU worker threads spawn.
        unsafe { std::env::set_var("VICTORY_STREAMLINE_DIR", &dir) };
    }
    if std::env::var_os("VICTORY_DLSS_PATH").is_none_or(|v| v.is_empty())
        && let Some(dir) = find_dir_with(&nv_candidates, "nvngx_dlss.dll")
    {
        // SAFETY: runs single-threaded at startup before title or GPU worker threads spawn.
        unsafe { std::env::set_var("VICTORY_DLSS_PATH", &dir) };
    }
    if std::env::var_os("VICTORY_FSR_PATH").is_none_or(|v| v.is_empty())
        && let Some(dir) = find_dir_with(&fsr_candidates, "amd_fidelityfx_loader_dx12.dll")
    {
        // SAFETY: runs single-threaded at startup before title or GPU worker threads spawn.
        unsafe { std::env::set_var("VICTORY_FSR_PATH", &dir) };
    }
    if std::env::var_os("VICTORY_XESS_PATH").is_none_or(|v| v.is_empty())
        && let Some(dir) = find_dir_with_any(&xess_candidates, &["libxess.dll", "libxess_fg.dll"])
    {
        // SAFETY: runs single-threaded at startup before title or GPU worker threads spawn.
        unsafe { std::env::set_var("VICTORY_XESS_PATH", &dir) };
    }
    if std::env::var_os("VICTORY_MFG_UNLOCKER").is_none_or(|v| v.is_empty())
        && let Some(dll) = find_single_dll(&mfg_candidates)
    {
        // SAFETY: runs single-threaded at startup before title or GPU worker threads spawn.
        unsafe {
            std::env::set_var("VICTORY_MFG_UNLOCKER", &dll);
            // Marks it as discovered, not named by the user, so the GPU layer may
            // leave it out where the card's own DLSS-G covers what is asked.
            std::env::set_var("VICTORY_MFG_UNLOCKER_AUTO", "1");
        }
    }
}

/// Ensures Agility SDK, NVIDIA DLSS/Streamline, and AMD FSR runtimes exist
/// before launching via `victory play` (skipped when `VICTORY_NO_AUTO_FETCH=1`).
pub fn ensure_for_play(title_exe: &Path) {
    let title_dir = title_exe.parent().unwrap_or(Path::new("."));
    crate::agility::ensure_for_play();
    auto_wire_runtime_paths(title_dir);
    if auto_fetch_disabled() {
        return;
    }
    if std::env::var_os("VICTORY_DLSS_PATH").is_none_or(|v| v.is_empty())
        || std::env::var_os("VICTORY_STREAMLINE_DIR").is_none_or(|v| v.is_empty())
    {
        let _ = get_dlss();
        auto_wire_runtime_paths(title_dir);
    }
    if std::env::var_os("VICTORY_FSR_PATH").is_none_or(|v| v.is_empty()) {
        let _ = get_fsr();
        auto_wire_runtime_paths(title_dir);
    }
    crate::vise::ensure_for_play(title_dir);
}

/// Locates `game_scarlett_master.exe` from an explicit path, the folder beside
/// `victory.exe`, `VICTORY_GAME_DIR`, or the current working directory.
pub fn find_game_exe(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Ok(p);
        }
        let nested = p.join("game_scarlett_master.exe");
        if nested.is_file() {
            return Ok(nested);
        }
        bail!("title executable not found at {}", p.display());
    }
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(p) = exe.parent()
    {
        dirs.push(p.to_path_buf());
    }
    if let Ok(cfg) = victory_core::Config::load()
        && let Some(g) = cfg.game_dir
    {
        dirs.push(g);
    }
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd);
    }
    for d in &dirs {
        let candidate = d.join("game_scarlett_master.exe");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!(
        "game_scarlett_master.exe not found (pass the path explicitly or set VICTORY_GAME_DIR)"
    )
}

#[derive(Default, Debug, Clone)]
pub struct PlayFlags {
    pub res: Option<String>,
    pub dlss: Option<String>,
    pub upscaler: Option<String>,
    pub fg_type: Option<String>,
    pub framegen: Option<String>,
    pub fps: Option<u32>,
    pub native_mouse: bool,
    pub no_auto_fetch: bool,
    pub no_vise: bool,
}

pub fn map_resolution(res: &str) -> Option<String> {
    let trimmed = res.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "4k" | "2160" | "2160p" | "3840x2160" => Some("3840x2160".to_owned()),
        "5120x1440" => Some("5120x1440".to_owned()),
        "3440x1440" => Some("3440x1440".to_owned()),
        "1440" | "1440p" | "2560x1440" => Some("2560x1440".to_owned()),
        "1080" | "1080p" | "1080to1440" | "1920x1080" => Some("1920x1080".to_owned()),
        "936" | "936p" | "1664x936" => Some("1664x936".to_owned()),
        "720" | "720p" | "626" | "540" | "360" | "1280x720" => Some("1280x720".to_owned()),
        other if other.contains('x') => Some(other.to_owned()),
        _ => None,
    }
}

pub fn map_upscaler_mode(dlss: &str) -> Option<&'static str> {
    victory_game::settings::named_upscaler_mode(dlss).map(|choice| choice.text)
}

pub fn map_framegen_mult(fg: &str) -> Option<&'static str> {
    match fg.trim().to_ascii_lowercase().as_str() {
        "0" | "1" | "off" | "false" | "none" => Some("off"),
        "2" | "2x" => Some("2x"),
        "3" | "3x" => Some("3x"),
        "4" | "4x" => Some("4x"),
        "5" | "5x" => Some("5x"),
        "6" | "6x" => Some("6x"),
        _ => None,
    }
}

fn set_env_if_unset(var: &'static str, val: &str) {
    if std::env::var_os(var).is_none_or(|v| v.is_empty()) {
        // SAFETY: called on main thread during CLI startup before worker or title threads spawn.
        unsafe { std::env::set_var(var, val) };
    }
}

pub fn apply_play_flags(flags: &PlayFlags) {
    let _ = flags.native_mouse;
    if flags.no_auto_fetch {
        set_env_if_unset("VICTORY_NO_AUTO_FETCH", "1");
    }
    if flags.no_vise {
        set_env_if_unset("VICTORY_VISE", "0");
    }
    if let Some(res) = flags.res.as_deref().and_then(map_resolution) {
        set_env_if_unset("VICTORY_RESOLUTION", &res);
    }

    let fg_is_fsr4 = flags
        .fg_type
        .as_deref()
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("fsr4"));
    let dlss_off = flags
        .dlss
        .as_deref()
        .is_some_and(|d| d.trim().eq_ignore_ascii_case("off"));
    let fg_mapped = flags.framegen.as_deref().and_then(map_framegen_mult);
    let fg_active = fg_mapped.is_some_and(|m| m != "off");
    let upscaler_explicit_off = flags
        .upscaler
        .as_deref()
        .is_some_and(|u| u.trim().eq_ignore_ascii_case("off"));

    if let Some(up) = flags.upscaler.as_deref() {
        let lower = up.trim().to_ascii_lowercase();
        match lower.as_str() {
            "auto" | "default" | "dittosr" => {}
            "off" | "dlss" | "fsr" | "xess" => {
                set_env_if_unset("VICTORY_UPSCALER", &lower);
            }
            _ => {}
        }
    } else if fg_is_fsr4 {
        set_env_if_unset("VICTORY_UPSCALER", "fsr");
    } else if dlss_off && !fg_active {
        set_env_if_unset("VICTORY_UPSCALER", "off");
    }

    if dlss_off && fg_active && !upscaler_explicit_off {
        set_env_if_unset("VICTORY_UPSCALER_SCALE", "native");
    } else if let Some(scale) = flags.dlss.as_deref().and_then(map_upscaler_mode) {
        set_env_if_unset("VICTORY_UPSCALER_SCALE", scale);
    }

    if let Some(fg_type) = flags.fg_type.as_deref() {
        let mapped = match fg_type.trim().to_ascii_lowercase().as_str() {
            "dlss" => Some("dlss"),
            "fsr" | "fsr4" => Some("fsr"),
            "xess" | "xefg" => Some("xess"),
            _ => None,
        };
        if let Some(generator) = mapped {
            set_env_if_unset("VICTORY_FRAME_GENERATOR", generator);
        }
    }

    if let Some(v) = fg_mapped {
        set_env_if_unset("VICTORY_FRAME_GENERATION", v);
    }

    if let Some(fps) = flags.fps {
        if fps == 0 {
            set_env_if_unset("VICTORY_FRAME_RATE", "1000");
        } else if (1..=1000).contains(&fps) {
            set_env_if_unset("VICTORY_FRAME_RATE", &fps.to_string());
        }
    }
}
