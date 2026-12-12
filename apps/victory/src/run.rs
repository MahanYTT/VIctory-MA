use std::path::Path;

use anyhow::{Context, Result};

use crate::{Console, Unimplemented};

fn env_var_os(primary: &str, fallback: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(primary).or_else(|| std::env::var_os(fallback))
}

pub fn run(
    exe: &Path,
    unimplemented: Unimplemented,
    strict: bool,
    execute: bool,
    console: Option<Console>,
    stream_budget: Option<u64>,
    card_budget: Option<u64>,
    title_args: &[String],
) -> Result<()> {
    use std::sync::Arc;
    use victory_hle::{HleResolver, HostPolicy};
    use victory_loader::{BindReport, UnimplementedPolicy, WithTitleDlls};

    // A title that relaunched itself: the old process must be gone first.
    victory_hle::modules::lifecycle::wait_for_previous();
    let abs_exe = std::path::absolute(exe).unwrap_or_else(|_| exe.to_path_buf());
    let exe = abs_exe.as_path();
    let cfg = victory_core::Config::load()?;
    let original = std::fs::read(exe).with_context(|| format!("reading {}", exe.display()))?;
    let prepared = victory_loader::prepare(&original)?;
    let original_hash = prepared.original_hash.clone();
    let hash = prepared.original_hash.to_hex();
    let build = victory_game::identify(&hash);
    match build {
        Some(build) => println!("build          {} ({hash})", build.label),
        None => println!("build          unknown ({hash})"),
    }

    let title_dir = exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if hash.starts_with(RETAIL_BUILD_HASH_PREFIX) {
        let skip_file_check = std::env::var("VICTORY_SKIP_FILE_CHECK").ok();
        check_required_package_files(title_dir, execute, skip_file_check.as_deref())?;
    }
    // A missing manifest leaves id 0 and no storage quota.
    let manifest =
        std::fs::read_to_string(title_dir.join("MicrosoftGame.config")).unwrap_or_default();
    let title = victory_hle::runtime::Title::from_manifest(&manifest);
    let settings = cfg.data_dir.join(format!("{:08X}", title.id)).join("settings.ini");
    let keep = victory_hle::settings::layer_value(&settings, "keep_graphics_pipelines");
    let keep_env = env_var_os("VICTORY_KEEP_GRAPHICS_PIPELINES", "VICTORY_KEEP_GRAPHICS_PIPELINES");
    victory_hle::modules::d3d12x::configure_graphics_pipeline_residency(keep_graphics_pipelines(
        keep_env.as_deref(),
        keep.as_deref(),
    ));
    let images = cfg.cache_subdir("images")?;
    victory_hle::modules::d3d12x::use_shader_cache(cfg.cache_subdir("shaders")?, pipelines_dir(&cfg, &settings)?);
    // Our replacement shaders, before the title starts.
    victory_hle::modules::d3d12x::shader_replace::open().map_err(anyhow::Error::msg)?;
    // DirectStorage's decoded results, beside the translations.
    victory_hle::modules::dstorage::use_cache(cfg.cache_subdir("dstorage")?);
    // Keep an owner in this scope until the watchdog guard has joined its worker.
    let image = Arc::new(victory_loader::load(&prepared, &images)?);
    // The title's watchdog is fed while a draw or dispatch waits for its
    // pipeline (`victory_gpu::pipeline`, "wait for every pipeline").
    if let Some(heartbeat) = victory_loader::watchdog_heartbeat(image.base(), &original_hash) {
        victory_hle::modules::d3d12x::feed_watchdog_at(heartbeat);
    }

    // The program is mapped from the copy `load` wrote: the file's bytes
    // and their patched copy are not read again, and were held for the
    // whole run (two blocks of 114.7 MB each for the title, in
    // physical memory: one run's memory map).
    drop(prepared);
    victory_hle::runtime::set_main_image(image.base());
    victory_hle::runtime::set_image_path(image.base(), exe);
    victory_hle::modules::kernel::set_title_args(exe, title_args);
    println!(
        "mapped at      {:#x} (preferred {:#x})",
        image.base(),
        image.info().image_base
    );
    let resolver = HleResolver::new(if strict {
        HostPolicy::none()
    } else {
        HostPolicy::default()
    });
    let wanted = |dll: &str| title_dll(&resolver.host, dll);
    let storage = cfg.data_subdir(&format!("{:08X}/storage", title.id))?;
    println!(
        "title          {:08X}, storage {} ({} MB)",
        title.id,
        storage.display(),
        title.storage_bytes >> 20
    );
    // The console's fixed drives: the package as `G:`, temporary files `T:`.
    victory_hle::modules::files::mount_at('G', title_dir);
    let temp = cfg.data_subdir(&format!("{:08X}/temp", title.id))?;
    victory_hle::modules::files::mount_at('T', &temp);
    victory_hle::runtime::set_title(victory_hle::runtime::Title { storage, ..title });
    // The command line's console, else the one chosen in the settings menu
    // (kept beside the settings file), else Series X.
    let chosen = victory_hle::settings::chosen_console(&victory_hle::runtime::title().settings_file());
    victory_hle::settings::console_from_command_line(console.is_some());
    let console = console.unwrap_or(if chosen == Some(true) { Console::SeriesS } else { Console::SeriesX });
    victory_hle::console::set(match console {
        Console::SeriesX => victory_hle::console::Console::SeriesX,
        Console::SeriesS => victory_hle::console::Console::SeriesS,
    });
    println!("console        {}", victory_hle::console::current().name());
    victory_hle::cardmem::ask(card_budget.map(|mb| mb << 20));
    let dlls = victory_loader::load_title_dlls(image.info(), title_dir, &images, &wanted)?;
    for (name, dll) in &dlls {
        println!("title dll      {name} at {:#x}", dll.base());
        victory_hle::runtime::set_image_path(dll.base(), &title_dir.join(name));
    }

    let policy = match unimplemented {
        Unimplemented::Trap => UnimplementedPolicy::Trap,
        Unimplemented::Zero => UnimplementedPolicy::ReturnZero,
    };
    let with_dlls = WithTitleDlls {
        inner: &resolver,
        dlls: &dlls,
    };
    // The title's Bink exports go through the movie skipper when
    // VICTORY_SKIP_BINK / VICTORY_SKIP_INTRO ask for it (bound as before otherwise).
    let with_dlls = victory_hle::modules::bink::SkipMovies { inner: &with_dlls };
    let show = |name: &str, report: BindReport| {
        println!(
            "bound          {name}: {} hle, {} host, {} title, {} missing",
            report.hle,
            report.host,
            report.title,
            report.missing.len()
        );
        for m in &report.missing {
            println!("  missing      {}!{}", m.dll, m.symbol);
        }
    };
    for (name, dll) in &dlls {
        show(name, dll.bind_imports(&with_dlls, policy)?);
    }
    let exe_name = exe.file_name().unwrap_or_default().to_string_lossy();
    show(&exe_name, image.bind_imports(&with_dlls, policy)?);
    if !execute {
        println!("not executing (pass --execute to start the title)");
        return Ok(());
    }
    // Prevent Windows display sleep and screensavers while playing (especially
    // on gamepad or during cutscenes when no mouse/keyboard events arrive).
    #[cfg(windows)]
    struct SleepInhibitGuard;
    #[cfg(windows)]
    impl Drop for SleepInhibitGuard {
        fn drop(&mut self) {
            unsafe extern "system" {
                fn SetThreadExecutionState(es_flags: u32) -> u32;
            }
            const ES_CONTINUOUS: u32 = 0x8000_0000;
            // SAFETY: resets this thread's execution-state request on exit.
            unsafe {
                SetThreadExecutionState(ES_CONTINUOUS);
            }
        }
    }
    #[cfg(windows)]
    let _sleep_guard = {
        unsafe extern "system" {
            fn SetThreadExecutionState(es_flags: u32) -> u32;
        }
        const ES_CONTINUOUS: u32 = 0x8000_0000;
        const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
        const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
        // SAFETY: Win32 kernel32 call with documented execution-state flags.
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
        }
        SleepInhibitGuard
    };

    // Native PlayStation button prompts (Cross / Circle / Square / Triangle / L1-R2 / Touchpad)
    // and PC Keyboard key-cap prompts:
    //   VICTORY_PROMPTS=auto (default):
    //     VICTORY_CONTROLS=auto: follow the last device used, prompts already on
    //       screen included (key caps after a key or the mouse; PlayStation
    //       symbols after a DualSense/DS4; stock Xbox prompts after another
    //       pad). Until anything is used, as below.
    //     otherwise, chosen once at start:
    //       VICTORY_CONTROLS=mnk                      -> keyboard key caps
    //       a DualSense/DS4 pad is connected       -> PlayStation prompts
    //       VICTORY_CONTROLS=pad, or an XInput pad    -> stock Xbox prompts
    //       no controller at all                   -> keyboard key caps
    //   VICTORY_PROMPTS=playstation|ps|dualsense: force PlayStation prompts
    //   VICTORY_PROMPTS=keys|keycaps|keyboard|kb: force PC keyboard key-cap prompts
    //   VICTORY_PROMPTS=xbox: keep stock Xbox prompts
    {
        use victory_game::prompts::Style;
        let prompts_env = env_var_os("VICTORY_PROMPTS", "VICTORY_PROMPTS");
        let asked = prompts_asked(prompts_env.as_deref());
        let at_start = match asked {
            PromptsAsked::Auto => auto_prompt_style(),
            PromptsAsked::Xbox => None,
            PromptsAsked::Forced(style) => Some(style),
        };
        let live = asked == PromptsAsked::Auto
            && victory_hle::modules::gameinput::mouse::controls_mode()
                == victory_hle::modules::gameinput::mouse::ControlsMode::Auto;
        let plan: Option<(Vec<Style>, victory_game::prompts::hook::Pick, &str)> = if live {
            Some((
                vec![Style::KeyCaps, Style::PlayStation],
                Box::new(move || {
                    follow_last_input(victory_hle::modules::gameinput::last_input(), at_start)
                }),
                "Following the last device used",
            ))
        } else {
            at_start.map(|style| {
                let label = match style {
                    Style::PlayStation => "PlayStation symbols",
                    Style::KeyCaps => "Keyboard key caps",
                };
                let pick: victory_game::prompts::hook::Pick = Box::new(move || Some(style));
                (vec![style], pick, label)
            })
        };
        if let Some((styles, pick, label)) = plan {
            if styles.contains(&Style::KeyCaps)
                && victory_hle::modules::gameinput::mouse::mnk_enabled()
            {
                victory_game::prompts::use_bound_keys(
                    victory_hle::modules::gameinput::mouse::bound_keys(),
                );
            }

            if let Some(b) = build {
                match unsafe { victory_game::prompts::hook::install(&image, b.key_prompts, styles, pick) } {
                    Ok(()) => println!("prompts        {label}: hook placed"),
                    Err(refused) => println!("prompts        {label}: {refused}"),
                }
            }
        }
        victory_hle::modules::gameinput::install_dualsense_triggers();
    }
    // Reserve a virtual-only cushion below 4 GiB before the host D3D12 device
    // (e.g. AMD `amdxc64.dll`) is created, so the title's 32-bit descriptor
    // heap reservation always fits.
    victory_hle::modules::xmem::reserve_low4g_cushion();
    // Release DualSense adaptive triggers and stop pad rumble if `run` returns
    // normally or unwinds after startup.
    struct PadReleaseGuard;
    impl Drop for PadReleaseGuard {
        fn drop(&mut self) {
            victory_hle::modules::gameinput::shutdown();
        }
    }
    let _pad_release = PadReleaseGuard;
    let _awake = execute.then(victory_hle::awake::hold);
    // Which processors title threads run on, before anything starts one.
    victory_hle::modules::placement::start();
    // The settings file before the hooks that read it.
    victory_hle::settings::load(victory_hle::runtime::title().settings_file());
    // A new install: the recommended settings for this PC are offered once
    // (asked, never applied unasked).
    if execute {
        victory_hle::settings::recommend::offer();
    }
    if let Some(res) = victory_hle::settings::requested_resolution() {
        let series_s = matches!(console, Console::SeriesS);
        if matches!(res, (3440, 1440) | (5120, 1440)) {
            let legacy = if victory_hle::modules::d3d12x::virtual_hud() {
                anyhow::ensure!(!series_s, "experimental virtual HUD requires Series X");
                let size = victory_hle::modules::d3d12x::selected_virtual_size(res)
                    .context("HUD dimensions exceed supported texture limits")?;
                crate::hud_virtual::install(image.base(), &hash, &original, res)?;
                size
            } else {
                (3840, 2160)
            };
            // SAFETY: the mapped image is live and no title thread has started.
            unsafe { crate::hooks::ultrawide_output(&hash, image.base(), series_s, res, legacy)? };
            let _ = victory_core::NATIVE_OUTPUT.set(res);
            println!("resolution     native SDR display mode {}x{}", res.0, res.1);
        } else {
            crate::hooks::ui_pool_for_resolution(&hash, image.base(), series_s, res);
        }
    } else if matches!(console, Console::SeriesS) {
        victory_hle::modules::d3d12x::set_default_present_cap(1920, 1080);
    }
    drop(original);
    victory_loader::report_crashes();
    victory_loader::log_crashes_to(temp.with_file_name("crashes.log"));
    victory_hle::modules::kernel::report_host_aborts();
    victory_hle::runtime::use_console_timers();
    // Every thread's stack when the title stops for good (the stall observer).
    victory_hle::modules::d3d12x::stacks_at_stall(victory_loader::dump_stacks);
    #[cfg(feature = "diagnostics")]
    diagnostics();
    // Before any hook: it aims the title's instructions at moved arrays, and a detour's copy of some would not follow.
    crate::subrender::recording_threads(&hash, image.base());
    bvh_builder(&image, &hash)?;
    crate::hooks::constant_uploads(&hash, image.base());
    crate::hooks::fence_wait(&hash, image.base());
    crate::hooks::audio_mix_unlock(&hash, image.base());
    crate::hooks::spatial_audio_init(&hash, image.base());
    crate::hooks::capacities(&hash, image.base());
    crate::hooks::range_allocator(&hash, image.base());
    crate::pieces::install(&hash, image.base()).map_err(anyhow::Error::msg)?;
    crate::hooks::stream_pager(&hash, image.base(), stream_budget.map(|mb| mb << 20)).map_err(anyhow::Error::msg)?;
    crate::mips::install(&hash, image.base()).map_err(anyhow::Error::msg)?;
    crate::hooks::streamed_final(&hash, image.base());
    crate::hooks::render_phases(&hash, image.base());
    crate::hooks::render_phases_create(&hash, image.base());
    crate::hooks::reflex(&hash, image.base());
    crate::hooks::global_tables(&hash, image.base());
    crate::hooks::descriptor_tables(&hash, image.base());
    crate::hooks::wcheap_final(&hash, image.base());
    dlss(&hash, &image)?;
    if victory_hle::modules::d3d12x::virtual_hud()
        && let Some(mode) = victory_game::hooks::hooks(&hash).and_then(|hooks| hooks.upscaler_mode)
        && let Some(&output) = victory_core::NATIVE_OUTPUT.get()
        && crate::hooks::frame_reset_for_hud(image.base(), &mode)
    {
        crate::hud_virtual::configure_live(image.base(), image.base() + mode.reset_request, output);
    }
    crate::hooks::view_pool_free(&hash, image.base());
    crate::hooks::stream_band_choice(&hash, image.base());
    crate::hooks::settings(&hash, image.base());
    crate::hooks::lod_scale(&hash, image.base());
    crate::hooks::first_person(&hash, image.base());
    crate::hooks::population(&hash, image.base());
    // The vignette switch (F10), before the title runs.
    // SAFETY: the mapped title image; no title thread runs yet.
    unsafe { victory_hle::screenfx::install(&hash, image.base()) };
    // The gameplay camera's field of view (F10), before the title runs.
    // SAFETY: the mapped title image; no title thread runs yet.
    unsafe { victory_hle::fov::install(&hash, image.base()) };
    crate::hooks::rain_height_range(&hash, image.base());
    // The stuck weather (the `weather_fix` option, build 1.0.2.1 only), before the title runs.
    // SAFETY: the mapped title image; no title thread runs yet.
    unsafe { victory_hle::weather::install(&hash, image.base(), image.info().size_of_image as usize) };
    // The mouse on the world map (build 1.0.2.1 only), before the title runs.
    // SAFETY: the mapped title image; no title thread runs yet.
    unsafe { victory_hle::mapmouse::install(image.base()) };
    crate::copyback::install(&hash, image.base()).map_err(anyhow::Error::msg)?;
    #[cfg(feature = "diagnostics")]
    crate::hooks::mip_counts(&hash, image.base());
    #[cfg(feature = "diagnostics")]
    crate::hooks::speech(&hash, image.base());
    crate::hooks::video_planes(&hash, image.base());
    crate::heap_events::heap_events(&hash, image.base());
    // Direct 1:1 mouse camera (`VICTORY_MOUSE_CAMERA=direct`), before the title runs.
    // SAFETY: the mapped title image; no title thread runs yet.
    unsafe { victory_hle::mousehook::install(image.base()) };
    // Keyboard driving and the vehicle camera auto-center switch (both opt-in).
    // SAFETY: the mapped title image; no title thread runs yet.
    unsafe { victory_hle::vehicle::install(&hash, image.base()) };
    let late = LateDlls {
        host: resolver.host.clone(),
        title_dir: title_dir.to_owned(),
        cache_dir: images,
        policy,
        mapped: std::sync::Mutex::new(dlls.clone()),
        lock: LoaderLock::default(),
    };
    victory_hle::runtime::set_title_dll_loader(Box::new(move |file| {
        late.load(file, show).map_err(|e| format!("{e:#}"))
    }));
    // Notify native .asi/.dll mods that opt into the post-mapping callback
    // now that the title image is mapped and VIctory-MA hooks are installed.
    crate::mods::notify_game_ready(image.base(), image.info().size_of_image as usize, &hash);
    // Start only after setup succeeds, immediately before title code can run.
    // The guard joins its worker before the mapped image is released.
    let _title_watchdog = quiet_title_watchdog(image.base(), &original_hash);
    // SAFETY: imports are bound; from here on we run title code.
    let main =
        unsafe { image.clone().spawn_main(dlls, victory_hle::modules::placement::title_thread)? };
    let code = main
        .join()
        .map_err(|_| anyhow::anyhow!("title main thread panicked"))??;
    drop(_title_watchdog);
    println!("title exited with {code}");
    Ok(())
}

/// The folder compiled pipelines are kept in: `VICTORY_PIPELINE_CACHE_DIR`,
/// else `pipeline_cache_dir` of the title's settings file (read here, before
/// the title starts), else the cache's `pipelines`. A folder asked for that
/// is inside the source tree or cannot be made is said once, and the
/// cache's is used.
fn pipelines_dir(cfg: &victory_core::Config, settings: &Path) -> Result<std::path::PathBuf> {
    use victory_core::config::{PipelinesFrom, cache_dir_at, pipelines_override};
    let setting = victory_hle::settings::layer_value(settings, "pipeline_cache_dir");
    let env = env_var_os("VICTORY_PIPELINE_CACHE_DIR", "VICTORY_PIPELINE_CACHE_DIR");
    if let Some((dir, from)) = pipelines_override(env.as_deref(), setting.as_deref()) {
        let by = match from {
            PipelinesFrom::Env => "VICTORY_PIPELINE_CACHE_DIR".to_owned(),
            PipelinesFrom::Settings => format!("pipeline_cache_dir in {}", settings.display()),
        };
        match cache_dir_at(&dir) {
            Ok(dir) => {
                let fixed = from == PipelinesFrom::Env && pipelines_override(None, setting.as_deref()).is_some();
                println!(
                    "pipelines      kept in {} (from {by}){}",
                    dir.display(),
                    if fixed { "; fixed by the environment: pipeline_cache_dir (VICTORY_PIPELINE_CACHE_DIR)" } else { "" }
                );
                return Ok(dir);
            }
            Err(e) => tracing::warn!(
                "pipeline cache: {} (from {by}) cannot be used ({e:#}); the cache's pipelines folder is used",
                dir.display()
            ),
        }
    }
    cfg.cache_subdir("pipelines")
}

/// Whether warmed graphics pipelines stay resident: `VICTORY_KEEP_GRAPHICS_PIPELINES`
/// when set, else `keep_graphics_pipelines` in settings.ini. The variable is read
/// trimmed, as `VICTORY_PRELOAD` is: cmd's `set VICTORY_KEEP_GRAPHICS_PIPELINES=1 && ...`
/// leaves `1 `, which was read as off with no word. Any value but `0` or `1` is
/// still off, and is now said.
fn keep_graphics_pipelines(env: Option<&std::ffi::OsStr>, setting: Option<&str>) -> bool {
    let Some(value) = env else {
        return setting == Some("on");
    };
    match value.to_str().map(str::trim) {
        Some("1") => true,
        Some("0") => false,
        _ => {
            tracing::warn!(
                value = ?value,
                "VICTORY_KEEP_GRAPHICS_PIPELINES: not 0 or 1, graphics pipelines are not kept resident"
            );
            false
        }
    }
}

#[cfg(test)]
mod pipeline_residency_tests {
    use super::keep_graphics_pipelines;
    use std::ffi::OsStr;

    #[test]
    fn residency_is_opt_in_and_environment_overrides_the_settings_file() {
        assert!(!keep_graphics_pipelines(None, None));
        assert!(!keep_graphics_pipelines(None, Some("default")));
        assert!(!keep_graphics_pipelines(None, Some("off")));
        assert!(keep_graphics_pipelines(None, Some("on")));
        assert!(keep_graphics_pipelines(Some(OsStr::new("1")), Some("off")));
        assert!(!keep_graphics_pipelines(Some(OsStr::new("0")), Some("on")));
        assert!(!keep_graphics_pipelines(Some(OsStr::new("invalid")), Some("on")));
    }

    #[test]
    fn the_environment_value_is_read_trimmed() {
        // cmd's `set NAME=1 && victory ...` keeps the space before `&&`.
        assert!(keep_graphics_pipelines(Some(OsStr::new("1 ")), None));
        assert!(keep_graphics_pipelines(Some(OsStr::new(" 1\t")), Some("off")));
        assert!(!keep_graphics_pipelines(Some(OsStr::new("0 ")), Some("on")));
        assert!(!keep_graphics_pipelines(Some(OsStr::new("")), Some("on")));
        assert!(!keep_graphics_pipelines(Some(OsStr::new("11")), None));
    }
}

/// The title's calls into the console's ray-tracing structure builder
/// (`XboxBvhBuilder.dll`) go to `victory_gpu::bvh`, which answers the prebuild with the host's
/// sizes and the build, rehydrate and copy calls with host structures alone (the prebuild with
/// the DLL's own when the host has no ray tracing), and the title's structure memory is the
/// layer's buffers (`crate::hooks::bvh_memory`). Only if all four imports are there and both
/// memory functions are detoured; else no import is touched (a detour placed runs the function
/// as it was), and nothing builds the title's structures.
fn bvh_builder(image: &victory_loader::LoadedImage, hash: &str) -> Result<()> {
    use victory_hle::bvh;
    const DLL: &str = "xboxbvhbuilder";
    const PREBUILD: &str = "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@";
    let imports = [
        (PREBUILD, bvh::prebuild as *const () as usize),
        ("?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@", bvh::build as *const () as usize),
        ("?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@", bvh::rehydrate as *const () as usize),
        ("?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@", bvh::copy as *const () as usize),
    ];
    // All four first: one missing, or bound to nothing (the prebuild's is called without host
    // ray tracing), leaves every slot as it was.
    let bound = |symbol: &str| image.bound_import(DLL, symbol).is_some_and(|(_, at)| at != 0);
    if let Some((missing, _)) = imports.iter().find(|(symbol, _)| !bound(symbol)) {
        tracing::warn!("hook: none for the ray-tracing structure builder: no bound import {missing}");
        return Ok(());
    }
    if !crate::hooks::bvh_memory(hash, image.base()) {
        tracing::warn!("hook: none for the ray-tracing structure builder: its structure memory's functions are not detoured");
        return Ok(());
    }
    let mut console_prebuild = 0;
    for (symbol, entry) in imports {
        let original = image.hook_import(DLL, symbol, entry)?;
        if symbol == PREBUILD {
            console_prebuild = original.unwrap_or(0);
        }
        tracing::debug!("hook: {symbol} (host ray tracing)");
    }
    bvh::now_hooked(console_prebuild);
    Ok(())
}

fn fg_env_requests_multi(val: Option<&str>) -> bool {
    let Some(v) = val.map(|s| s.trim().to_ascii_lowercase()) else {
        return false;
    };
    matches!(
        v.as_str(),
        "1" | "2" | "2x" | "3" | "3x" | "4" | "4x" | "5" | "5x" | "6" | "6x"
    )
}

/// Unless `VICTORY_UPSCALER=off` (or `0`): the title's FidelityFX upscaler is answered
/// by DLSS, FSR or DittoSR (`victory_gpu::dlss`, `victory_gpu::fsr`): the four
/// FidelityFX imports go to the layer and the title's upscaler pick is
/// detoured to the FidelityFX path. Everything is checked first (the build's
/// hooks, the imports, NGX, AMD's runtime and DittoSR's on the host device);
/// each one missing is said, and with none the title is left as it is.
fn dlss(hash: &str, image: &victory_loader::LoadedImage) -> Result<()> {
    use victory_hle::dlss;
    const DLL: &str = "amd_fidelityfx_loader_xbox";
    let mode = victory_game::hooks::hooks(hash).and_then(|h| h.upscaler_mode);
    if !dlss::wanted() {
        if fg_env_requests_multi(victory_core::switch::env("VICTORY_FRAME_GENERATION").as_deref()) {
            let msg = "dlss: VICTORY_UPSCALER=off disables DLSS/FSR upscaling hooks, so Frame Generation \
                       (VICTORY_FRAME_GENERATION) cannot run because depth and motion vectors come from \
                       the upscaler dispatch. Use native-resolution upscaling instead \
                       (VICTORY_UPSCALER=default or dlss with VICTORY_UPSCALER_SCALE=native).";
            tracing::warn!("{msg}");
            eprintln!("{msg}");
        }
        if let Some(mode) = mode {
            crate::hooks::upscaler_mode_pick_only(image.base(), &mode);
        }
        return Ok(());
    }
    let not_used = |why: &str| {
        println!("dlss           not used: {why}");
        dlss::not_used(why);
        if let Some(mode) = mode {
            crate::hooks::upscaler_mode_pick_only(image.base(), &mode);
        }
    };
    let Some(mode) = mode else {
        println!("dlss           not used: no hooks for this build (the upscaler's pick)");
        dlss::not_used("no hooks for this build (the upscaler's pick)");
        return Ok(());
    };
    let imports = [
        ("ffxCreateContext", dlss::create_context as *const () as usize),
        ("ffxDestroyContext", dlss::destroy_context as *const () as usize),
        ("ffxDispatch", dlss::dispatch as *const () as usize),
        ("ffxQuery", dlss::query as *const () as usize),
    ];
    if let Some((missing, _)) = imports.iter().find(|(symbol, _)| image.bound_import(DLL, symbol).is_none()) {
        not_used(&format!("no import {missing}"));
        return Ok(());
    }
    // Each upscaler readied by itself: one missing leaves the other.
    #[cfg(windows)]
    if !crate::agility::on_wine()
        && !std::env::var_os("VICTORY_NO_AUTO_FETCH").is_some_and(|v| v == "1")
    {
        victory_hle::dlss::set_auto_fetch(crate::sdks::spawn_background_get_dlss);
        victory_hle::ffx::set_auto_fetch(crate::sdks::spawn_background_get_fsr);
    }
    let mut ready = false;
    let (amd, ditto) = (victory_hle::ffx::Library::Amd, victory_hle::ffx::Library::Ditto);
    let dlss_prepared = dlss::prepare();
    crate::agility::sync_after_device();
    #[cfg(windows)]
    if !crate::agility::on_wine()
        && !std::env::var_os("VICTORY_NO_AUTO_FETCH").is_some_and(|v| v == "1")
        && !victory_hle::ffx::amd_runtime_present()
        && (dlss_prepared.is_err() || dlss::fsr_asked() || victory_hle::dlssfg::fsr_asked())
    {
        println!("dlss           FSR: fetching AMD FidelityFX SDK v2.4.0 into %LOCALAPPDATA%\\victory\\amd-fidelityfx...");
        tracing::info!("upscaler: fetching AMD FidelityFX SDK v2.4.0 into %LOCALAPPDATA%\\victory\\amd-fidelityfx");
        if let Err(e) = crate::sdks::get_fsr() {
            tracing::warn!(error = %e, "upscaler: automatic AMD FidelityFX SDK fetch failed");
        }
    }
    for (upscaler, name, prepared) in [
        (dlss::DLSS, "DLSS", dlss_prepared),
        (dlss::FSR, "FSR", victory_hle::fsr::prepare(amd)),
        (dlss::DITTO, "DittoSR", victory_hle::fsr::prepare(ditto)),
    ] {
        match prepared {
            Ok(line) => {
                println!("dlss           {name}: {line}");
                tracing::info!(upscaler = name, "{line}");
                ready = true;
            }
            Err(why) => {
                println!("dlss           {name} not there: {why}");
                tracing::info!(upscaler = name, reason = %why, "upscaler: runtime not available");
                dlss::missing(upscaler, &why);
            }
        }
    }
    if !ready {
        not_used("neither DLSS, FSR nor DittoSR is there");
        // #4191: frame generation goes by the layer's upscaler, and the menu
        // still takes it; said here, with what an UPDATE package alone lacks.
        println!("dlss           no frame generation in this run either: it goes by the layer's upscaler");
        if let Some(hint) = std::env::current_exe().ok().as_deref().and_then(Path::parent).and_then(runtimes_hint) {
            println!("dlss           {hint}");
        }
        return Ok(());
    }
    // The imports first: only the FidelityFX path calls them, and it is not
    // taken until the pick is detoured. The console's FidelityFX code is
    // never called.
    for (symbol, entry) in imports {
        image.hook_import(DLL, symbol, entry)?;
        tracing::debug!("hook: {symbol} (VICTORY_UPSCALER)");
    }
    if crate::hooks::upscaler_mode(image.base(), &mode) {
        // Frame generation goes by the upscaler dispatch's inputs.
        crate::hooks::camera_source(hash, image.base());
        // Each generator's answer: NGX's where DLSS's prepare made it
        // ready, AMD's where its runtime loads (`victory_hle::ffx::prepare`).
        for line in victory_hle::dlssfg::prepare() {
            println!("dlss           {line}");
            tracing::info!("{line}");
        }
    }
    Ok(())
}

/// What to say where neither the `fsr` nor the `dlss` folder is in
/// `exe_dir` (victory.exe's): an UPDATE package extracted into a new folder
/// has neither, and then no upscaler or frame generation of the layer's.
fn runtimes_hint(exe_dir: &Path) -> Option<&'static str> {
    (!exe_dir.join("fsr").is_dir() && !exe_dir.join("dlss").is_dir()).then_some(
        "neither an fsr nor a dlss folder is beside victory.exe: the FULL package carries both, the UPDATE package neither (it goes over a FULL install)",
    )
}

#[cfg(test)]
mod runtimes_hint_tests {
    /// #4191: the UPDATE package alone has no `fsr` folder.
    #[test]
    fn the_hint_is_given_only_where_both_folders_are_missing() {
        let dir = std::env::temp_dir().join(format!("victory-runtimes-hint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(super::runtimes_hint(&dir).is_some());
        std::fs::create_dir_all(dir.join("fsr")).unwrap();
        assert!(super::runtimes_hint(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The debugging aids (README): scheduled stack dumps.
#[cfg(feature = "diagnostics")]
fn diagnostics() {
    victory_loader::dump_stacks_on_schedule();
    victory_hle::modules::audio::timing_probe();
}

/// DLLs the host or our runtime provide are never taken from the title.
fn title_dll(host: &victory_hle::HostPolicy, dll: &str) -> bool {
    !host.allows(dll) && !victory_hle::registry().iter().any(|m| m.serves(dll))
}

/// Title DLLs the title loads itself (`LoadLibrary`) that nothing imports,
/// e.g. The title's upscaler behind its FidelityFX loader.
struct LateDlls {
    host: victory_hle::HostPolicy,
    title_dir: std::path::PathBuf,
    cache_dir: std::path::PathBuf,
    policy: victory_loader::UnimplementedPolicy,
    /// Every title DLL mapped so far, to bind new ones against.
    mapped: std::sync::Mutex<Vec<(String, victory_loader::LoadedImage)>>,
    lock: LoaderLock,
}

impl LateDlls {
    /// Every `LoadLibrary` of the title comes here first. Returns a title
    /// image called `file`, mapping it and the title DLLs it needs first,
    /// binding them and running their `DllMain` on the calling thread, as
    /// the Windows loader would; `None` if `file` is no title image.
    fn load(
        &self,
        file: &str,
        show: impl Fn(&str, victory_loader::BindReport),
    ) -> Result<Option<usize>> {
        use victory_hle::runtime::{forget_image, image_named, set_image_path};
        // Waits while another thread initialises a DLL; a `DllMain` that
        // loads another DLL re-enters.
        self.lock.hold(|| {
            if let Some(base) = image_named(file) {
                return Ok(Some(base));
            }
            let new = {
                let mut mapped = self.mapped.lock().unwrap_or_else(|e| e.into_inner());
                let wanted = |dll: &str| title_dll(&self.host, dll) && image_named(dll).is_none();
                let new = victory_loader::load_title_dll(
                    file,
                    &self.title_dir,
                    &self.cache_dir,
                    &wanted,
                )?;
                let hle = victory_hle::HleResolver::new(self.host.clone());
                let old = victory_loader::WithTitleDlls {
                    inner: &hle,
                    dlls: &mapped,
                };
                let resolver = victory_loader::WithTitleDlls {
                    inner: &old,
                    dlls: &new,
                };
                // As at startup: Bink imports of DLLs loaded later too.
                let resolver = victory_hle::modules::bink::SkipMovies { inner: &resolver };
                for (name, dll) in &new {
                    println!(
                        "title dll      {name} at {:#x} (loaded by the title)",
                        dll.base()
                    );
                    show(name, dll.bind_imports(&resolver, self.policy)?);
                    set_image_path(dll.base(), &self.title_dir.join(name));
                }
                // Visible before their `DllMain`s run, which may load more.
                mapped.extend(new.iter().cloned());
                new
            };
            let failed = new.iter().enumerate().find_map(|(i, (name, dll))| {
                // SAFETY: bound above, dependencies attached first.
                let attached = unsafe { dll.attach() };
                attached
                    .err()
                    .map(|e| (i, e.context(format!("attaching {name}"))))
            });
            let Some((i, error)) = failed else {
                return Ok(new.last().map(|(_, dll)| dll.base()));
            };
            // As `LoadLibrary` does when a `DllMain` fails: detach what this
            // load attached (the failed one too) and unmap all of it.
            let bases: Vec<_> = new.iter().map(|(_, d)| d.base()).collect();
            self.mapped
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(_, d)| !bases.contains(&d.base()));
            for (_, done) in new[..=i].iter().rev() {
                // SAFETY: attached (or failing to) on this thread just now.
                unsafe { done.detach() };
            }
            for (_, dll) in new {
                forget_image(dll.base());
                // SAFETY: detached, and no title code holds it yet.
                unsafe { dll.unload() };
            }
            Err(error)
        })
    }
}

/// The Windows loader lock's shape: one thread at a time, re-entered by
/// the thread that holds it.
#[derive(Default)]
struct LoaderLock {
    owner: std::sync::Mutex<(Option<std::thread::ThreadId>, usize)>,
    free: std::sync::Condvar,
}

impl LoaderLock {
    fn hold<T>(&self, f: impl FnOnce() -> T) -> T {
        let me = std::thread::current().id();
        let lock = || self.owner.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut owner = lock();
            while owner.0.is_some_and(|o| o != me) {
                owner = self.free.wait(owner).unwrap_or_else(|e| e.into_inner());
            }
            *owner = (Some(me), owner.1 + 1);
        }
        // Released on every path out of `hold`, including a panicking `f`:
        // otherwise a panic inside a DLL load leaves the count at 1 and the
        // owner at a dead thread, and every later `hold` waits forever.
        struct Release<'a>(&'a LoaderLock);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                let mut owner = self.0.owner.lock().unwrap_or_else(|e| e.into_inner());
                owner.1 -= 1;
                if owner.1 == 0 {
                    owner.0 = None;
                    self.0.free.notify_one();
                }
            }
        }
        let _release = Release(self);
        f()
    }
}

#[cfg(test)]
mod loader_lock_tests {
    use super::LoaderLock;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    /// A panicking closure inside `hold` must not leak the lock: later
    /// `hold`s from other threads must still get in (pre-fix they hang,
    /// because the owner stays `Some(dead thread)` and the count at 1).
    #[test]
    fn hold_releases_the_lock_when_the_closure_panics() {
        let lock = Arc::new(LoaderLock::default());
        let panicked = {
            let lock = lock.clone();
            // Keep the panic message out of the test log.
            let hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(|_| {}));
            let result = std::thread::spawn(move || {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| lock.hold(|| panic!("dll load failed"))))
            })
            .join()
            .expect("the worker thread itself must not panic");
            std::panic::set_hook(hook);
            result
        };
        assert!(panicked.is_err(), "the panic must propagate out of hold");

        let counter = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        let worker = {
            let lock = lock.clone();
            let counter = counter.clone();
            std::thread::spawn(move || {
                lock.hold(|| {
                    counter.fetch_add(1, Ordering::SeqCst);
                });
                let _ = tx.send(());
            })
        };
        // Fail rather than hang if the lock leaked.
        assert!(
            rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "hold() deadlocked after a panicking load"
        );
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        let _ = worker.join();
    }
}

/// What `VICTORY_PROMPTS` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PromptsAsked {
    /// `auto`, and unset, empty or unknown: chosen at start.
    Auto,
    /// `xbox`: the title's own prompts.
    Xbox,
    /// `playstation` (`ps`, `dualsense`) or `keys` (`keycaps`, `keyboard`, `kb`).
    Forced(victory_game::prompts::Style),
}

/// `VICTORY_PROMPTS`, as [`victory_core::switch::word`] reads it.
fn prompts_asked(value: Option<&std::ffi::OsStr>) -> PromptsAsked {
    use victory_game::prompts::Style;
    let words = [
        "auto",
        "playstation",
        "ps",
        "dualsense",
        "keys",
        "keycaps",
        "keyboard",
        "kb",
        "xbox",
    ];
    match victory_core::switch::word_in("VICTORY_PROMPTS", value, &words) {
        Some("xbox") => PromptsAsked::Xbox,
        Some("playstation" | "ps" | "dualsense") => PromptsAsked::Forced(Style::PlayStation),
        Some("keys" | "keycaps" | "keyboard" | "kb") => PromptsAsked::Forced(Style::KeyCaps),
        _ => PromptsAsked::Auto,
    }
}

/// The prompt style `VICTORY_PROMPTS=auto` picks, once at start: key caps when
/// mouse & keyboard is asked for (`VICTORY_CONTROLS=mnk`) or no controller is
/// connected, PlayStation symbols for a DualSense/DS4, else the stock Xbox
/// prompts (`None`).
fn auto_prompt_style() -> Option<victory_game::prompts::Style> {
    use victory_hle::modules::gameinput::{self, mouse::ControlsMode};
    let mode = gameinput::mouse::controls_mode();
    let style = pick_prompt_style(
        mode,
        gameinput::playstation_pad_present,
        gameinput::xinput_pad_present,
    );
    tracing::info!(
        controls = match mode {
            ControlsMode::Mnk => "mnk",
            ControlsMode::Pad => "pad",
            ControlsMode::Auto => "auto",
        },
        style = match style {
            Some(victory_game::prompts::Style::KeyCaps) => "key caps",
            Some(victory_game::prompts::Style::PlayStation) => "PlayStation",
            None => "Xbox",
        },
        "prompts: VICTORY_PROMPTS=auto picked the button style"
    );
    style
}

/// What `VICTORY_PROMPTS=auto` shows under `VICTORY_CONTROLS=auto` for the last
/// device used: key caps for the keyboard and mouse, PlayStation symbols for
/// a native DualSense/DS4, and for another pad (XInput or SDL, which do not
/// say what it is) PlayStation symbols when a PlayStation pad was there at
/// start, else the stock Xbox prompts (`None`). `at_start` until anything is
/// used.
fn follow_last_input(
    last: Option<victory_hle::modules::gameinput::LastInput>,
    at_start: Option<victory_game::prompts::Style>,
) -> Option<victory_game::prompts::Style> {
    use victory_game::prompts::Style;
    use victory_hle::modules::gameinput::LastInput;
    match last {
        None => at_start,
        Some(LastInput::KeyboardMouse) => Some(Style::KeyCaps),
        Some(LastInput::PlayStationPad) => Some(Style::PlayStation),
        Some(LastInput::Pad) => (at_start == Some(Style::PlayStation)).then_some(Style::PlayStation),
    }
}

/// [`auto_prompt_style`]'s choice; the pad checks are asked only when needed
/// (an empty XInput slot is slow to answer).
fn pick_prompt_style(
    mode: victory_hle::modules::gameinput::mouse::ControlsMode,
    playstation_pad: impl FnOnce() -> bool,
    xinput_pad: impl FnOnce() -> bool,
) -> Option<victory_game::prompts::Style> {
    use victory_game::prompts::Style;
    use victory_hle::modules::gameinput::mouse::ControlsMode;
    if mode == ControlsMode::Mnk {
        Some(Style::KeyCaps)
    } else if playstation_pad() {
        Some(Style::PlayStation)
    } else if mode == ControlsMode::Pad || xinput_pad() {
        None
    } else {
        Some(Style::KeyCaps)
    }
}

#[cfg(test)]
mod prompt_style_tests {
    use super::{PromptsAsked, follow_last_input, pick_prompt_style, prompts_asked};
    use victory_hle::modules::gameinput::LastInput;
    use victory_game::prompts::Style;
    use victory_hle::modules::gameinput::mouse::ControlsMode;
    use std::ffi::OsStr;

    #[test]
    fn prompts_variable_maps_each_word_to_its_style() {
        let asked = |v: &str| prompts_asked(Some(OsStr::new(v)));
        assert_eq!(prompts_asked(None), PromptsAsked::Auto, "unset");
        assert_eq!(asked("auto"), PromptsAsked::Auto);
        assert_eq!(asked("xbox"), PromptsAsked::Xbox);
        for v in ["playstation", "ps", "dualsense", " PS "] {
            assert_eq!(asked(v), PromptsAsked::Forced(Style::PlayStation), "{v:?}");
        }
        for v in ["keys", "keycaps", "keyboard", "kb", "Keys\r"] {
            assert_eq!(asked(v), PromptsAsked::Forced(Style::KeyCaps), "{v:?}");
        }
    }

    #[test]
    fn prompts_variable_reads_empty_and_unknown_as_auto() {
        for v in ["", "key", "playstation5", "1"] {
            let asked = prompts_asked(Some(OsStr::new(v)));
            assert_eq!(asked, PromptsAsked::Auto, "{v:?}");
        }
    }

    #[test]
    fn mouse_and_keyboard_asked_for_shows_key_caps_even_with_pads() {
        assert_eq!(pick_prompt_style(ControlsMode::Mnk, || true, || true), Some(Style::KeyCaps));
    }

    #[test]
    fn playstation_pad_shows_playstation_symbols() {
        assert_eq!(pick_prompt_style(ControlsMode::Auto, || true, || false), Some(Style::PlayStation));
        assert_eq!(pick_prompt_style(ControlsMode::Pad, || true, || false), Some(Style::PlayStation));
    }

    #[test]
    fn xbox_pad_or_pad_mode_keeps_xbox_prompts() {
        assert_eq!(pick_prompt_style(ControlsMode::Auto, || false, || true), None);
        assert_eq!(pick_prompt_style(ControlsMode::Pad, || false, || false), None);
    }

    #[test]
    fn auto_prompts_follow_the_last_device_used() {
        for at_start in [None, Some(Style::KeyCaps), Some(Style::PlayStation)] {
            assert_eq!(follow_last_input(None, at_start), at_start, "nothing used yet");
            assert_eq!(
                follow_last_input(Some(LastInput::KeyboardMouse), at_start),
                Some(Style::KeyCaps),
                "{at_start:?}"
            );
            assert_eq!(
                follow_last_input(Some(LastInput::PlayStationPad), at_start),
                Some(Style::PlayStation),
                "{at_start:?}"
            );
        }
        // Started on key caps with no pad, then picked up an Xbox pad.
        assert_eq!(follow_last_input(Some(LastInput::Pad), Some(Style::KeyCaps)), None);
        assert_eq!(follow_last_input(Some(LastInput::Pad), None), None);
        assert_eq!(
            follow_last_input(Some(LastInput::Pad), Some(Style::PlayStation)),
            Some(Style::PlayStation)
        );
    }

    #[test]
    fn no_controller_shows_key_caps() {
        assert_eq!(pick_prompt_style(ControlsMode::Auto, || false, || false), Some(Style::KeyCaps));
    }

    #[test]
    fn mnk_never_asks_about_pads() {
        let style = pick_prompt_style(
            ControlsMode::Mnk,
            || panic!("PlayStation check asked"),
            || panic!("XInput check asked"),
        );
        assert_eq!(style, Some(Style::KeyCaps));
    }
}

/// The start options chosen in the settings menu (its own file beside the
/// title's settings file, `victory_hle::settings`): each variable the
/// environment does not set (or sets blank) is set from it, each budget the command line
/// does not give is taken from it. Run before the advisor, mods and title.
pub fn menu_choices(exe: &Path, stream: Option<u64>, card: Option<u64>) -> (Option<u64>, Option<u64>) {
    let Ok(cfg) = victory_core::Config::load() else { return (stream, card) };
    let abs_exe = std::path::absolute(exe).unwrap_or_else(|_| exe.to_path_buf());
    let title_dir = abs_exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let manifest = std::fs::read_to_string(title_dir.join("MicrosoftGame.config")).unwrap_or_default();
    let title = victory_hle::runtime::Title::from_manifest(&manifest);
    let Ok(storage) = cfg.data_subdir(&format!("{:08X}/storage", title.id)) else { return (stream, card) };
    let settings = storage.with_file_name("settings.ini");
    let value = |key: &str| victory_hle::settings::menu_value(&settings, key);
    let vars: [(&str, &'static str, &'static str, fn(&str) -> Option<&'static str>); 19] = [
        ("controls", "VICTORY_CONTROLS", "VICTORY_CONTROLS", |v| match v {
            "mnk" => Some("mnk"),
            "pad" => Some("pad"),
            _ => None,
        }),
        ("prompts", "VICTORY_PROMPTS", "VICTORY_PROMPTS", |v| match v {
            "xbox" => Some("xbox"),
            "playstation" => Some("playstation"),
            "keys" => Some("keys"),
            _ => None,
        }),
        ("ds_triggers", "VICTORY_DS_TRIGGERS", "VICTORY_DS_TRIGGERS", |v| match v {
            "0" => Some("0"),
            "1" => Some("1"),
            _ => None,
        }),
        ("ds_trigger_strength", "VICTORY_DS_TRIGGER_STRENGTH", "VICTORY_DS_TRIGGER_STRENGTH", |v| match v {
            "medium" => Some("medium"),
            "weak" => Some("weak"),
            "off" => Some("off"),
            _ => None,
        }),
        ("ds_lightbar", "VICTORY_DS_LIGHTBAR", "VICTORY_DS_LIGHTBAR", |v| match v {
            "off" => Some("off"),
            "blue" => Some("blue"),
            "red" => Some("red"),
            "amber" => Some("amber"),
            "magenta" => Some("magenta"),
            "white" => Some("white"),
            _ => None,
        }),
        ("ds_haptics", "VICTORY_DS_HAPTICS", "VICTORY_DS_HAPTICS", |v| match v {
            "0" => Some("0"),
            "1" => Some("1"),
            _ => None,
        }),
        ("haptics_gain", "VICTORY_HAPTICS_GAIN_DB", "VICTORY_HAPTICS_GAIN_DB", |v| match v {
            "0" => Some("0"),
            "4" => Some("4"),
            "6" => Some("6"),
            "8" => Some("8"),
            "10" => Some("10"),
            "12" => Some("12"),
            "14" => Some("14"),
            _ => None,
        }),
        ("mfg_unlocker", "VICTORY_MFG_UNLOCKER", "VICTORY_MFG_UNLOCKER", |v| (v == "1").then_some("1")),
        ("fg_backend", "VICTORY_FG_BACKEND", "VICTORY_FG_BACKEND", |v| (v == "streamline").then_some("streamline")),
        ("perf_overlay", "VICTORY_PERF_OVERLAY", "VICTORY_PERF_OVERLAY", |v| match v {
            "mini" => Some("mini"),
            "1" | "medium" => Some("medium"),
            _ => None,
        }),
        ("advisor", "VICTORY_NO_ADVISOR", "VICTORY_NO_ADVISOR", |v| (v == "0").then_some("1")),
        ("stretch", "VICTORY_STRETCH", "VICTORY_STRETCH", |v| (v == "1").then_some("1")),
        ("sharpener", "VICTORY_SHARPENER", "VICTORY_SHARPENER", |v| match v {
            "cas" => Some("cas"),
            "rcas" => Some("rcas"),
            _ => None,
        }),
        ("display_mode", "VICTORY_DISPLAY_MODE", "VICTORY_DISPLAY_MODE", |v| (v == "borderless").then_some("borderless")),
        ("panel_corner", "VICTORY_PANEL_CORNER", "VICTORY_PANEL_CORNER", |v| match v {
            "top-right" => Some("top-right"),
            "bottom-left" => Some("bottom-left"),
            "bottom-right" => Some("bottom-right"),
            _ => None,
        }),
        ("panel_opacity", "VICTORY_PANEL_OPACITY", "VICTORY_PANEL_OPACITY", |v| match v {
            "0" => Some("0"),
            "25" => Some("25"),
            "75" => Some("75"),
            "100" => Some("100"),
            _ => None,
        }),
        ("panel_small_detail", "VICTORY_PANEL_SMALL_DETAIL", "VICTORY_PANEL_SMALL_DETAIL", |v| (v == "0").then_some("0")),
        ("panel_scale", "VICTORY_PANEL_SCALE", "VICTORY_PANEL_SCALE", |v| match v {
            "50" => Some("50"),
            "60" => Some("60"),
            "70" => Some("70"),
            "80" => Some("80"),
            "90" => Some("90"),
            "110" => Some("110"),
            "120" => Some("120"),
            "130" => Some("130"),
            "140" => Some("140"),
            "150" => Some("150"),
            _ => None,
        }),
        ("panel_color", "VICTORY_PANEL_COLOR", "VICTORY_PANEL_COLOR", |v| match v {
            "plum" => Some("plum"),
            "graphite" => Some("graphite"),
            "navy" => Some("navy"),
            "petrol" => Some("petrol"),
            "forest" => Some("forest"),
            "wine" => Some("wine"),
            "violet" => Some("violet"),
            "brown" => Some("brown"),
            "midnight" => Some("midnight"),
            _ => None,
        }),
    ];
    for (key, var, fallback, to) in vars {
        if victory_hle::settings::env_chooses(std::env::var_os(var).as_deref())
            || victory_hle::settings::env_chooses(std::env::var_os(fallback).as_deref())
        {
            continue;
        }
        if let Some(to) = value(key).as_deref().and_then(to) {
            // SAFETY: at the start, before any thread of ours reads the environment.
            unsafe { std::env::set_var(var, to) };
            victory_hle::settings::set_by_menu(var);
            println!("settings       menu: {var}={to}");
        }
    }
    // Honor legacy VIctory/VIctory-MA `settings.ini` keys (`borderless`, `antilag2`) when unset in env.
    if std::env::var_os("VICTORY_DISPLAY_MODE").is_none()
        && std::env::var_os("VICTORY_DISPLAY_MODE").is_none()
        && victory_hle::settings::layer_value(&settings, "borderless")
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "on" | "1" | "true"))
    {
        // SAFETY: at the start, before any thread of ours reads the environment.
        unsafe { std::env::set_var("VICTORY_DISPLAY_MODE", "borderless") };
        victory_hle::settings::set_by_menu("VICTORY_DISPLAY_MODE");
    }
    if std::env::var_os("VICTORY_ANTILAG2").is_none()
        && std::env::var_os("VICTORY_ANTILAG2").is_none()
        && let Some(al2) = victory_hle::settings::layer_value(&settings, "antilag2")
    {
        let mapped = match al2.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" => Some("0"),
            "on" | "1" | "true" => Some("1"),
            _ => None,
        };
        if let Some(to) = mapped {
            // SAFETY: at the start, before any thread of ours reads the environment.
            unsafe { std::env::set_var("VICTORY_ANTILAG2", to) };
            victory_hle::settings::set_by_menu("VICTORY_ANTILAG2");
        }
    }
    let budget = |key: &str| value(key).and_then(|v| crate::parse_budget_mb(&v).ok());
    (stream.or_else(|| budget("stream_budget")), card.or_else(|| budget("card_budget")))
}
/// `VICTORY_TITLE_WATCHDOG=0`: the title's watchdog is told to quit. It ends
/// the process when its heartbeat has not changed for 30 one-second ticks,
/// by writing to address 0 (`+0x23cf683`, which reads as a crash); victory
/// feeds the heartbeat while a draw waits for its pipeline, but a stall
/// elsewhere (stream-in, a long driver call) still trips it. In
/// VIctory-NVIDIA every run on an RTX 5060 Laptop that ended at
/// `+0x23cf683` had stood 30 s with its frames stopped first. The flag is
/// set again every half second, as the title may clear it while it starts.
/// Off by default: with it a real hang stays a hang instead of ending.
struct QuietTitleWatchdog {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Drop for QuietTitleWatchdog {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(worker) = self.worker.take() {
            // Wake the worker immediately; joining guarantees it can no longer
            // touch the mapped image when run returns and drops it.
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

fn quiet_title_watchdog(base: usize, hash: &blake3::Hash) -> Option<QuietTitleWatchdog> {
    if !env_var_os("VICTORY_TITLE_WATCHDOG", "VICTORY_TITLE_WATCHDOG")
        .is_some_and(|v| v.to_str().is_some_and(|s| s.trim() == "0"))
    {
        return None;
    }
    let Some(flag) = victory_loader::watchdog_quit_flag(base, hash) else {
        eprintln!(
            "VICTORY_TITLE_WATCHDOG=0: the title's watchdog is not where it is in 1.0.2.1; left alone"
        );
        return None;
    };
    eprintln!("VICTORY_TITLE_WATCHDOG=0: the title's 30 s watchdog is told to quit");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_stop = std::sync::Arc::clone(&stop);
    let worker = std::thread::Builder::new()
        .name("victory-watchdog-off".to_owned())
        .spawn(move || {
            // SAFETY: the guard joins this worker before the mapped image is
            // dropped, so this writable byte remains valid for the worker's life.
            let byte = unsafe { &*(flag as *const std::sync::atomic::AtomicU8) };
            while !worker_stop.load(std::sync::atomic::Ordering::Acquire) {
                byte.fetch_or(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::park_timeout(std::time::Duration::from_millis(500));
            }
        });
    match worker {
        Ok(worker) => Some(QuietTitleWatchdog {
            stop,
            worker: Some(worker),
        }),
        Err(error) => {
            eprintln!(
                "VICTORY_TITLE_WATCHDOG=0: the title's watchdog could not be told to quit: {error}"
            );
            None
        }
    }
}

#[cfg(test)]
mod quiet_title_watchdog_tests {
    use super::QuietTitleWatchdog;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn dropping_the_guard_stops_and_joins_its_worker() {
        let stop = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker_finished = Arc::clone(&finished);
        let worker = std::thread::spawn(move || {
            while !worker_stop.load(Ordering::Acquire) {
                std::thread::park();
            }
            worker_finished.store(true, Ordering::Release);
        });

        drop(QuietTitleWatchdog {
            stop,
            worker: Some(worker),
        });
        assert!(finished.load(Ordering::Acquire));
    }
}

/// First 16 hex digits of the BLAKE3 hash of the retail 1.0.2.1 executable.
const RETAIL_BUILD_HASH_PREFIX: &str = "b99f876b74d4a77f";

/// Expected byte length of `data\ttdb\graphics\ttdb_graphics.ttpf` in the retail package.
const TTDB_GRAPHICS_EXPECTED_BYTES: u64 = 34_411_776;

fn format_grouped_bytes(bytes: u64) -> String {
    let digits = bytes.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Verifies required retail game package files before loading or compiling shaders.
pub(crate) fn check_required_package_files(
    title_dir: &Path,
    execute: bool,
    skip: Option<&str>,
) -> anyhow::Result<()> {
    check_required_package_files_with_size(
        title_dir,
        TTDB_GRAPHICS_EXPECTED_BYTES,
        execute,
        skip,
    )
}

fn check_required_package_files_with_size(
    title_dir: &Path,
    expected_bytes: u64,
    execute: bool,
    skip: Option<&str>,
) -> anyhow::Result<()> {
    let ttdb_graphics = title_dir
        .join("data")
        .join("ttdb")
        .join("graphics")
        .join("ttdb_graphics.ttpf");
    let expected_display = format_grouped_bytes(expected_bytes);
    let actual_bytes = std::fs::metadata(&ttdb_graphics)
        .ok()
        .filter(|meta| meta.is_file())
        .map(|meta| meta.len())
        .unwrap_or(0);
    if actual_bytes == 0 {
        let message = format!(
            "{} is missing (expected {expected_display} bytes): incomplete game folder (without data\\ttdb\\graphics\\ttdb_graphics.ttpf, the game crashes right after the title screen at +0x3e42541). Restore that file from your complete game package",
            ttdb_graphics.display()
        );
        tracing::error!("{message}");
        if execute && skip.map(str::trim) != Some("1") {
            anyhow::bail!("{message} (set VICTORY_SKIP_FILE_CHECK=1 to start anyway)");
        }
        return Ok(());
    }
    if actual_bytes != expected_bytes {
        tracing::warn!(
            "{} has unexpected size: {} bytes (expected {expected_display} bytes)",
            ttdb_graphics.display(),
            format_grouped_bytes(actual_bytes)
        );
    }
    Ok(())
}

#[cfg(test)]
mod package_file_check_tests {
    use super::{
        TTDB_GRAPHICS_EXPECTED_BYTES, check_required_package_files,
        check_required_package_files_with_size, format_grouped_bytes,
    };
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempTitleDir(PathBuf);

    impl TempTitleDir {
        fn new(tag: &str) -> Self {
            static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "victory-package-check-{}-{tag}-{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temporary title directory");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn ttdb_graphics_path(&self) -> PathBuf {
            self.0
                .join("data")
                .join("ttdb")
                .join("graphics")
                .join("ttdb_graphics.ttpf")
        }
    }

    impl Drop for TempTitleDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_ttdb_graphics_bails_when_executing_without_skip() {
        let dir = TempTitleDir::new("missing-bail");
        let err = check_required_package_files(dir.path(), true, None)
            .expect_err("missing ttdb_graphics.ttpf must abort execution");
        let msg = format!("{err:#}");
        let expected_path = dir.ttdb_graphics_path();
        assert!(
            msg.contains(&format!(
                "{} is missing (expected 34,411,776 bytes): incomplete game folder (without data\\ttdb\\graphics\\ttdb_graphics.ttpf, the game crashes right after the title screen at +0x3e42541). Restore that file from your complete game package",
                expected_path.display()
            )),
            "unexpected error message: {msg}"
        );
        assert!(
            msg.ends_with("(set VICTORY_SKIP_FILE_CHECK=1 to start anyway)"),
            "missing skip hint in error: {msg}"
        );

        assert!(check_required_package_files(dir.path(), true, Some("0")).is_err());
        assert!(check_required_package_files(dir.path(), true, Some("")).is_err());
    }

    #[test]
    fn zero_byte_ttdb_graphics_bails_when_executing_without_skip() {
        let dir = TempTitleDir::new("zero-byte");
        let ttdb = dir.ttdb_graphics_path();
        std::fs::create_dir_all(ttdb.parent().expect("graphics parent")).expect("create dirs");
        std::fs::write(&ttdb, b"").expect("write empty ttdb_graphics.ttpf");

        let err = check_required_package_files(dir.path(), true, None)
            .expect_err("0-byte ttdb_graphics.ttpf must be treated as missing");
        assert!(format!("{err:#}").contains("+0x3e42541"));
    }

    #[test]
    fn missing_ttdb_graphics_succeeds_when_not_executing_or_skipped() {
        let dir = TempTitleDir::new("skip-or-dry-run");
        check_required_package_files(dir.path(), false, None)
            .expect("dry-run without --execute must not bail");
        check_required_package_files(dir.path(), true, Some("1"))
            .expect("VICTORY_SKIP_FILE_CHECK=1 must allow startup");
        check_required_package_files(dir.path(), true, Some(" 1 \r\n"))
            .expect("trimmed VICTORY_SKIP_FILE_CHECK=1 must allow startup");
    }

    #[test]
    fn nonzero_other_size_warns_and_succeeds() {
        let dir = TempTitleDir::new("other-size");
        let ttdb = dir.ttdb_graphics_path();
        std::fs::create_dir_all(ttdb.parent().expect("graphics parent")).expect("create dirs");
        std::fs::write(&ttdb, [0xAB; 128]).expect("write non-zero mismatched file");

        check_required_package_files(dir.path(), true, None)
            .expect("non-zero mismatched size must only warn and not block startup");
    }

    #[test]
    fn fg_env_requests_multi_distinguishes_off_from_multipliers() {
        use super::fg_env_requests_multi;
        for off in [None, Some(""), Some("0"), Some("off"), Some(" OFF "), Some("default")] {
            assert!(!fg_env_requests_multi(off), "{off:?}");
        }
        for on in ["1", "2", "2x", " 3X ", "4", "4x", "5x", "6", "6x"] {
            assert!(fg_env_requests_multi(Some(on)), "{on:?}");
        }
    }

    #[test]
    fn exact_expected_size_succeeds() {
        let dir = TempTitleDir::new("exact-size");
        let ttdb = dir.ttdb_graphics_path();
        std::fs::create_dir_all(ttdb.parent().expect("graphics parent")).expect("create dirs");

        std::fs::write(&ttdb, [0xCD; 64]).expect("write 64-byte test package");
        check_required_package_files_with_size(dir.path(), 64, true, None)
            .expect("exact parameterized size must succeed");

        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&ttdb)
            .expect("open ttdb_graphics.ttpf for set_len");
        file.set_len(TTDB_GRAPHICS_EXPECTED_BYTES)
            .expect("set_len to retail byte count");
        drop(file);
        check_required_package_files(dir.path(), true, None)
            .expect("exact 34,411,776-byte file must succeed");
        assert_eq!(format_grouped_bytes(TTDB_GRAPHICS_EXPECTED_BYTES), "34,411,776");
    }
}
