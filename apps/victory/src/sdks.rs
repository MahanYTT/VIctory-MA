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
fn auto_fetch_disabled() -> bool {
    crate::agility::on_wine()
        || std::env::var_os("VICTORY_NO_AUTO_FETCH").is_some_and(|v| v == "1")
}

#[cfg(windows)]
fn run_embedded_ps1(name: &str, script: &str, to: &Path) -> Result<()> {
    if auto_fetch_disabled() {
        bail!("PowerShell SDK fetch is skipped (Wine/Proton or VICTORY_NO_AUTO_FETCH=1)");
    }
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
pub fn spawn_background_get_dlss() {
    use std::sync::atomic::{AtomicBool, Ordering};
    if crate::agility::on_wine()
        || std::env::var_os("VICTORY_NO_AUTO_FETCH").is_some_and(|v| v == "1")
    {
        return;
    }
    static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    if IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("victory-fetch-dlss".to_owned())
        .spawn(|| {
            struct Reset;
            impl Drop for Reset {
                fn drop(&mut self) {
                    IN_FLIGHT.store(false, Ordering::Release);
                }
            }
            let _reset = Reset;
            tracing::info!(
                "DLSS: fetching NVIDIA Streamline, DLSS, and DLSS-G SDKs into %LOCALAPPDATA%\\victory\\nvidia-sdk in the background..."
            );
            match get_dlss() {
                Ok(()) => tracing::info!("DLSS: NVIDIA Streamline, DLSS, and DLSS-G SDKs fetched and ready"),
                Err(e) => tracing::warn!(error = %e, "DLSS: background NVIDIA SDK fetch failed"),
            }
        });
    if spawned.is_err() {
        IN_FLIGHT.store(false, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy)]
struct DlssFetchInputs {
    arch: victory_hle::mfg::Arch,
    dlss_wanted: bool,
    dlss_sr_asked: bool,
    dlss_fg_asked: bool,
    streamline_requested: bool,
    mfg_requested: bool,
    external_mfg_needs_streamline: bool,
    has_sr: bool,
    has_fg: bool,
    has_streamline: bool,
}

fn should_fetch_dlss(i: DlssFetchInputs) -> bool {
    let streamline_or_mfg = i.streamline_requested || i.mfg_requested;
    let is_nvidia_rtx_or_asked = i.arch != victory_hle::mfg::Arch::Other
        || i.dlss_sr_asked
        || i.dlss_fg_asked
        || streamline_or_mfg;
    if !is_nvidia_rtx_or_asked || (!i.dlss_wanted && !streamline_or_mfg) {
        return false;
    }
    let need_fg = matches!(
        i.arch,
        victory_hle::mfg::Arch::Ada | victory_hle::mfg::Arch::Blackwell
    ) || i.dlss_fg_asked
        || streamline_or_mfg;
    let need_streamline = i.streamline_requested || i.external_mfg_needs_streamline;
    !(i.has_sr && (!need_fg || i.has_fg) && (!need_streamline || i.has_streamline))
}

#[cfg(windows)]
pub fn ensure_dlss_for_play(title_exe: &Path) {
    if let Some(dir) = title_exe.parent().filter(|p| !p.as_os_str().is_empty()) {
        victory_hle::dlss::set_title_dir(dir.to_path_buf());
    }
    if crate::agility::on_wine()
        || std::env::var_os("VICTORY_NO_AUTO_FETCH")
            .is_some_and(|v| v.to_string_lossy().trim() == "1")
    {
        return;
    }
    let arch = victory_hle::mfg::arch();
    let env_lower = |name: &str| {
        victory_core::switch::env(name).map(|v| v.trim().to_ascii_lowercase())
    };
    let dlss_sr_asked = victory_hle::dlss::dlss_asked()
        || matches!(env_lower("VICTORY_UPSCALER").as_deref(), Some("dlss" | "1"));
    let dlss_fg_asked = victory_hle::dlssfg::dlss_asked()
        || matches!(env_lower("VICTORY_FRAME_GENERATOR").as_deref(), Some("dlss" | "1"));
    // Check VICTORY_FG_BACKEND directly rather than calling `slfg::backend_streamline()`,
    // whose OnceLock would otherwise latch before `mods::load_mfg()` can call `slfg::prefer()`.
    let streamline_requested = matches!(
        env_lower("VICTORY_FG_BACKEND").as_deref(),
        Some("streamline" | "sl")
    );
    let mfg_dll_set = victory_core::switch::env_os("VICTORY_MFG_UNLOCKER_DLL")
        .is_some_and(|v| !v.is_empty());
    let mfg_requested = victory_hle::mfg::enabled() || mfg_dll_set;
    let external_mfg_needs_streamline = mfg_dll_set
        || (victory_hle::mfg::enabled() && arch == victory_hle::mfg::Arch::AmpereTuring);
    let streamline_or_mfg = streamline_requested || mfg_requested;
    let is_nvidia_rtx_or_asked =
        arch != victory_hle::mfg::Arch::Other || dlss_sr_asked || dlss_fg_asked || streamline_or_mfg;
    let dlss_wanted = victory_hle::dlss::wanted();
    if !is_nvidia_rtx_or_asked || (!dlss_wanted && !streamline_or_mfg) {
        return;
    }
    let (has_sr, has_fg) = victory_hle::dlss::nvidia_models_present();
    let need_streamline = streamline_requested || external_mfg_needs_streamline;
    let has_streamline = !need_streamline || victory_hle::slfg::find_runtime().is_ok();
    if !should_fetch_dlss(DlssFetchInputs {
        arch,
        dlss_wanted,
        dlss_sr_asked,
        dlss_fg_asked,
        streamline_requested,
        mfg_requested,
        external_mfg_needs_streamline,
        has_sr,
        has_fg,
        has_streamline,
    }) {
        return;
    }
    println!(
        "dlss           fetching NVIDIA Streamline, DLSS, and DLSS-G SDKs into %LOCALAPPDATA%\\victory\\nvidia-sdk..."
    );
    tracing::info!(
        ?arch,
        has_sr,
        has_fg,
        need_streamline,
        has_streamline,
        "dlss: fetching NVIDIA Streamline, DLSS, and DLSS-G SDKs into %LOCALAPPDATA%\\victory\\nvidia-sdk"
    );
    if let Err(e) = get_dlss() {
        tracing::warn!(error = %e, "dlss: automatic NVIDIA SDK fetch failed");
    }
}

#[cfg(windows)]
pub fn get_fsr() -> Result<()> {
    let home = victory_core::config::default_home()?;
    let to = home.join("amd-fidelityfx");
    run_embedded_ps1("get-amd-fsr.ps1", FETCH_AMD, &to)
}

#[cfg(windows)]
pub fn spawn_background_get_fsr() {
    if crate::agility::on_wine()
        || std::env::var_os("VICTORY_NO_AUTO_FETCH").is_some_and(|v| v == "1")
    {
        return;
    }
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
        victory_hle::settings::set_by_cli(primary);
    }
}

fn plan_legacy_play_envs(
    flags: &LegacyPlayFlags,
    is_set: impl Fn(&str) -> bool,
    arch: impl FnOnce() -> victory_hle::mfg::Arch,
) -> Vec<(&'static str, String)> {
    let _ = flags.native_mouse;
    let mut out = Vec::new();
    let mut push_if_unset = |primary: &'static str, fallback: &'static str, val: &str| {
        if !is_set(primary) && !is_set(fallback) {
            out.push((primary, val.to_owned()));
        }
    };

    if let Some(res) = flags.res.as_deref().and_then(map_legacy_resolution) {
        push_if_unset("VICTORY_RESOLUTION", "VICTORY_RESOLUTION", res);
    }
    let fg_is_fsr4 = flags
        .fg_type
        .as_deref()
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("fsr4"));
    let dlss_off = flags
        .dlss
        .as_deref()
        .is_some_and(|d| d.trim().eq_ignore_ascii_case("off"));
    let fg_active = flags.framegen.is_some_and(|m| m >= 2);
    let upscaler_explicit_off = flags
        .upscaler
        .as_deref()
        .is_some_and(|u| u.trim().eq_ignore_ascii_case("off"));

    if let Some(up) = flags.upscaler.as_deref() {
        let lower = up.trim().to_ascii_lowercase();
        match lower.as_str() {
            "auto" | "default" => {
                push_if_unset("VICTORY_UPSCALER", "VICTORY_UPSCALER", "default");
            }
            "off" | "dlss" | "fsr" | "dittosr" => {
                push_if_unset("VICTORY_UPSCALER", "VICTORY_UPSCALER", &lower);
            }
            _ => {}
        }
    } else if fg_is_fsr4 {
        push_if_unset("VICTORY_UPSCALER", "VICTORY_UPSCALER", "fsr");
    } else if dlss_off && !fg_active {
        push_if_unset("VICTORY_UPSCALER", "VICTORY_UPSCALER", "off");
    } else if (dlss_off && fg_active)
        || flags.dlss.as_deref().and_then(map_legacy_upscaler_mode).is_some()
    {
        push_if_unset("VICTORY_UPSCALER", "VICTORY_UPSCALER", "default");
    }

    if dlss_off && fg_active && !upscaler_explicit_off {
        push_if_unset("VICTORY_UPSCALER_SCALE", "VICTORY_UPSCALER_SCALE", "native");
    } else if let Some(dlss) = flags.dlss.as_deref()
        && let Some(scale) = map_legacy_upscaler_mode(dlss)
    {
        push_if_unset("VICTORY_UPSCALER_SCALE", "VICTORY_UPSCALER_SCALE", scale);
    }

    if let Some(fg_type) = flags.fg_type.as_deref() {
        let mapped = match fg_type.trim().to_ascii_lowercase().as_str() {
            "auto" | "default" => Some("default"),
            "dlss" => Some("dlss"),
            "fsr" | "fsr4" => Some("fsr"),
            "mvfg" => Some("mvfg"),
            "ditto" | "dittosr" => Some("ditto"),
            _ => None,
        };
        if let Some(generator) = mapped {
            push_if_unset("VICTORY_FRAME_GENERATOR", "VICTORY_FRAME_GENERATOR", generator);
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
            push_if_unset("VICTORY_FRAME_GENERATION", "VICTORY_FRAME_GENERATION", v);
        }
        if mult >= 3
            && !is_set("VICTORY_MFG_UNLOCKER")
            && !is_set("VICTORY_FORCE_MFG_RTX40")
            && arch() == victory_hle::mfg::Arch::Ada
        {
            push_if_unset("VICTORY_MFG_UNLOCKER", "VICTORY_FORCE_MFG_RTX40", "1");
        }
    }

    if let Some(fps) = flags.fps
        && matches!(fps, 30 | 40 | 60)
    {
        let text = fps.to_string();
        push_if_unset("VICTORY_FRAME_RATE", "VICTORY_FRAME_RATE", &text);
    }

    out
}

pub fn apply_legacy_play_flags(flags: &LegacyPlayFlags) {
    let planned = plan_legacy_play_envs(
        flags,
        |var| std::env::var_os(var).is_some(),
        victory_hle::mfg::arch,
    );
    for (var, val) in planned {
        set_env_if_unset(var, var, &val);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DlssFetchInputs, LegacyPlayFlags, is_compiled_pipeline_artifact, map_legacy_resolution,
        map_legacy_upscaler_mode, plan_legacy_play_envs, should_fetch_dlss,
    };
    use victory_hle::mfg::Arch;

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
    fn dlss_off_with_framegen_maps_to_native_aa_unless_upscaler_explicitly_off() {
        let with_fg = LegacyPlayFlags {
            dlss: Some("off".to_owned()),
            framegen: Some(2),
            ..Default::default()
        };
        let planned = plan_legacy_play_envs(&with_fg, |_| false, || Arch::Other);
        assert!(
            planned.contains(&("VICTORY_UPSCALER", "default".to_owned())),
            "expected VICTORY_UPSCALER=default so stale upscaler=off in settings.ini is cleared: {planned:?}"
        );
        assert!(
            planned.contains(&("VICTORY_UPSCALER_SCALE", "native".to_owned())),
            "expected native scale: {planned:?}"
        );
        assert!(planned.contains(&("VICTORY_FRAME_GENERATION", "2x".to_owned())));

        // Scenario B: `--dlss quality --fg-type dlss --framegen 2` with `--upscaler` omitted (Auto)
        // resets any prior broken `upscaler = fsr` / `upscaler = off` entry in `settings.ini`.
        let auto_upscaler = LegacyPlayFlags {
            dlss: Some("quality".to_owned()),
            fg_type: Some("dlss".to_owned()),
            framegen: Some(2),
            ..Default::default()
        };
        let planned_auto = plan_legacy_play_envs(&auto_upscaler, |_| false, || Arch::Ada);
        assert!(planned_auto.contains(&("VICTORY_UPSCALER", "default".to_owned())));
        assert!(planned_auto.contains(&("VICTORY_UPSCALER_SCALE", "quality".to_owned())));
        assert!(planned_auto.contains(&("VICTORY_FRAME_GENERATOR", "dlss".to_owned())));
        assert!(planned_auto.contains(&("VICTORY_FRAME_GENERATION", "2x".to_owned())));

        // Explicit `--upscaler off` still wins over `--dlss off --framegen 2`.
        let explicit_off = LegacyPlayFlags {
            upscaler: Some("off".to_owned()),
            dlss: Some("off".to_owned()),
            framegen: Some(2),
            ..Default::default()
        };
        let planned_off = plan_legacy_play_envs(&explicit_off, |_| false, || Arch::Other);
        assert!(planned_off.contains(&("VICTORY_UPSCALER", "off".to_owned())));
        assert!(!planned_off.iter().any(|(k, _)| *k == "VICTORY_UPSCALER_SCALE"));

        // Without framegen, `--dlss off` still sets `VICTORY_UPSCALER=off`.
        let no_fg = LegacyPlayFlags {
            dlss: Some("off".to_owned()),
            framegen: Some(0),
            ..Default::default()
        };
        let planned_no_fg = plan_legacy_play_envs(&no_fg, |_| false, || Arch::Other);
        assert!(planned_no_fg.contains(&("VICTORY_UPSCALER", "off".to_owned())));
        assert!(!planned_no_fg.iter().any(|(k, _)| *k == "VICTORY_UPSCALER_SCALE"));
    }

    #[test]
    fn auto_and_default_flags_map_to_default_and_ada_mfg_auto_enables() {
        let flags = LegacyPlayFlags {
            upscaler: Some("auto".to_owned()),
            fg_type: Some("auto".to_owned()),
            framegen: Some(3),
            ..Default::default()
        };
        let ada = plan_legacy_play_envs(&flags, |_| false, || Arch::Ada);
        assert!(ada.contains(&("VICTORY_UPSCALER", "default".to_owned())));
        assert!(ada.contains(&("VICTORY_FRAME_GENERATOR", "default".to_owned())));
        assert!(ada.contains(&("VICTORY_FRAME_GENERATION", "3x".to_owned())));
        assert!(ada.contains(&("VICTORY_MFG_UNLOCKER", "1".to_owned())));

        // Non-Ada GPUs do not auto-set VICTORY_MFG_UNLOCKER.
        let blackwell = plan_legacy_play_envs(&flags, |_| false, || Arch::Blackwell);
        assert!(!blackwell.iter().any(|(k, _)| *k == "VICTORY_MFG_UNLOCKER"));

        // Explicit VICTORY_FORCE_MFG_RTX40 or VICTORY_MFG_UNLOCKER in env is respected.
        let preset = plan_legacy_play_envs(&flags, |v| v == "VICTORY_FORCE_MFG_RTX40", || Arch::Ada);
        assert!(!preset.iter().any(|(k, _)| *k == "VICTORY_MFG_UNLOCKER"));

        // `"default"` also maps cleanly on both flags.
        let defaults = LegacyPlayFlags {
            upscaler: Some("default".to_owned()),
            fg_type: Some("default".to_owned()),
            ..Default::default()
        };
        let planned_defaults = plan_legacy_play_envs(&defaults, |_| false, || Arch::Other);
        assert!(planned_defaults.contains(&("VICTORY_UPSCALER", "default".to_owned())));
        assert!(planned_defaults.contains(&("VICTORY_FRAME_GENERATOR", "default".to_owned())));
    }

    #[test]
    fn dlss_fetch_policy_matches_gpu_arch_and_missing_files() {
        let base = DlssFetchInputs {
            arch: Arch::Ada,
            dlss_wanted: true,
            dlss_sr_asked: false,
            dlss_fg_asked: false,
            streamline_requested: false,
            mfg_requested: false,
            external_mfg_needs_streamline: false,
            has_sr: true,
            has_fg: true,
            has_streamline: false,
        };
        // Ada with SR + FG present and Streamline not requested -> skip fetch.
        assert!(!should_fetch_dlss(base));
        // Ada missing FG model -> fetch even when FSR might be active in settings.ini.
        assert!(should_fetch_dlss(DlssFetchInputs { has_fg: false, ..base }));
        // Ada with Streamline requested and Streamline missing -> fetch.
        assert!(should_fetch_dlss(DlssFetchInputs { streamline_requested: true, ..base }));
        // Non-NVIDIA GPU with no NVIDIA request -> skip fetch.
        assert!(!should_fetch_dlss(DlssFetchInputs {
            arch: Arch::Other,
            has_sr: false,
            has_fg: false,
            ..base
        }));
        // Ada with VICTORY_UPSCALER=off and no Streamline/MFG -> skip fetch.
        assert!(!should_fetch_dlss(DlssFetchInputs {
            dlss_wanted: false,
            has_sr: false,
            has_fg: false,
            ..base
        }));
        // Ampere with SR present and no FG/MFG/Streamline requested -> skip fetch.
        assert!(!should_fetch_dlss(DlssFetchInputs {
            arch: Arch::AmpereTuring,
            has_fg: false,
            ..base
        }));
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
