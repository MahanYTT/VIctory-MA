//! `victory`: the VIctory-MA command-line front end.
//!
//! Every command reads the user's own files and writes only to stdout or to
//! the user's cache directory (outside the repository).

mod advisor;
mod agility;
mod census;
mod copyback;
mod heap_events;
mod hooks;
mod host_name;
mod hud_virtual;
mod inspect;
mod mips;
mod mods;
#[cfg(windows)]
mod nvprofile;
mod pieces;
mod run;
mod sdks;
mod shader;
mod subrender;
mod translate;
mod ziplogs;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

/// The process's allocator: mimalloc v3 (3.3.2, as the `mimalloc` crate
/// bundles it with its default features), whose per-thread heaps keep the
/// translation workers and the recording threads from queueing on the
/// system heap's locks. It replaces no `malloc`: only what goes through
/// Rust's global allocator comes from mimalloc (ours, and the blocks
/// `XMemAllocDefault` takes with `std::alloc::alloc`), while the title's
/// CRT `malloc`, `XMemVirtualAlloc`, the graphics runtime and the driver
/// keep the system's heaps and `VirtualAlloc`, and no block is freed by an
/// allocator other than its own. Its memory comes from `VirtualAlloc` with
/// no fixed address, only a hint from 2 TiB up that falls back to an
/// address the OS picks when that range is taken, so its blocks normally
/// lie above 2^40 as the system heap's do: the same exposure, not a
/// guarantee. Freed pages are scheduled for decommit once
/// `MIMALLOC_PURGE_DELAY` (1000 ms by default) has passed, and that expiry
/// is checked while the allocator runs or collects, so idle time alone
/// does not promise the memory back.
#[cfg(not(feature = "diagnostics"))]
#[global_allocator]
static HEAP: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// In diagnostics builds every block of ours is counted on its way to
/// mimalloc (`victory_gpu` `copystat`'s memory lines). Only this binary's own
/// `diagnostics` feature selects it: other binaries and the tests, and a
/// build that turns on just `victory-gpu/diagnostics` (feature unification
/// included), leave their allocator uncounted and those counters at zero.
#[cfg(feature = "diagnostics")]
#[global_allocator]
static HEAP: victory_gpu::Counting<mimalloc::MiMalloc> = victory_gpu::Counting(mimalloc::MiMalloc);

#[derive(Parser)]
#[command(
    name = "victory",
    version = option_env!("VICTORY_BUILD").unwrap_or(env!("CARGO_PKG_VERSION")),
    about = "VIctory-MA — Run an Xbox Series title natively on Windows"
)]
struct Cli {
    /// Display language (e.g. en, de, fr, es, pl, pt-BR, ru, tr, zh-CN, zh-TW, auto).
    #[arg(long, global = true, value_name = "TAG")]
    lang: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Summarise one PE image: headers, sections, imports, TLS, build id.
    Inspect {
        file: PathBuf,
        /// List every imported function.
        #[arg(long)]
        imports: bool,
        /// List every exported function.
        #[arg(long)]
        exports: bool,
    },
    /// Aggregate the imports of every PE image under the given paths and
    /// show which ones our runtime covers. Defaults to the game directory
    /// (`VICTORY_GAME_DIR`).
    Census {
        paths: Vec<PathBuf>,
        /// Do not count host pass-through as covered.
        #[arg(long)]
        strict: bool,
        /// List every missing `dll!function`, most used first.
        #[arg(long)]
        missing: bool,
    },
    /// List the `dll!export` pairs an import library describes.
    LibExports {
        lib: PathBuf,
        /// List every export, not just per-DLL counts.
        #[arg(long)]
        list: bool,
    },
    /// Find shader containers in files or directories (also inside engine
    /// archives, if uncompressed) and report their layout.
    ShaderInfo {
        paths: Vec<PathBuf>,
        /// Print one line per container found.
        #[arg(long)]
        verbose: bool,
        /// Also list the decoded native instructions (implies --verbose).
        #[arg(long)]
        disasm: bool,
    },
    /// Run every shader found (containers, SGD5 files) through the
    /// translator and report what it cannot handle yet.
    Translate {
        paths: Vec<PathBuf>,
        /// Check emitted DXIL with dxil.dll's validator (`VICTORY_DXIL`,
        /// else the newest Windows SDK's).
        #[arg(long)]
        validate: bool,
        /// Also create a host D3D12 pipeline for each emitted shader.
        #[arg(long)]
        pipelines: bool,
        /// Print one line per program and outcome.
        #[arg(long)]
        list: bool,
        /// Worker threads (default: every logical core).
        #[arg(long)]
        jobs: Option<std::num::NonZeroUsize>,
    },
    /// Prepare, map and bind a title executable; with --execute, run it.
    Run {
        exe: PathBuf,
        /// What unimplemented imports do when called.
        #[arg(long, value_enum, default_value_t = Unimplemented::Trap)]
        unimplemented: Unimplemented,
        /// Disable host pass-through (everything must be implemented by us).
        #[arg(long)]
        strict: bool,
        /// Actually start the title. Without it, stop after binding.
        #[arg(long)]
        execute: bool,
        /// The console model the title sees (device type, memory). Without
        /// it, the one chosen in the settings menu, else Series X.
        #[arg(long, value_enum)]
        console: Option<Console>,
        /// The title's budget for streamed memory (texture levels and
        /// geometry) in MB, in place of the one it sets for the console it
        /// sees: for a card with less memory than that console. Lower
        /// only; the title drops levels to fit.
        #[arg(long, value_name = "MB", value_parser = parse_budget_mb)]
        stream_budget: Option<u64>,
        /// The budget of the card's memory the layer goes by, in MB, in
        /// place of the system's where it is lower: for a card other
        /// programs share, or to run as a smaller card.
        #[arg(long, value_name = "MB", value_parser = parse_budget_mb)]
        card_budget: Option<u64>,
        /// Arguments for the title, after `--` (it reads the whole command
        /// line; a title that relaunches itself passes some).
        #[arg(last = true)]
        title_args: Vec<String>,
    },
    /// Locate `game_scarlett_master.exe` and run it directly (also the
    /// default when `victory.exe` is started with no subcommand).
    Play {
        exe: Option<PathBuf>,
        /// The console model the title sees (device type, memory). Without
        /// it, the one chosen in the settings menu, else Series X.
        #[arg(long, value_enum)]
        console: Option<Console>,
        /// Shorthand for `--console series-s` (MA Studios Launcher compatibility).
        #[arg(long)]
        series_s: bool,
        /// Output resolution shorthand (`1440`, `4k`, `1080to1440`, `3440x1440`, `5120x1440`, `720`).
        #[arg(long, value_name = "RES")]
        res: Option<String>,
        /// Upscaler quality mode (`quality`, `balanced`, `performance`, `ultraperformance`, `ultraquality`, `dlaa`, `off`).
        #[arg(long, value_name = "MODE")]
        dlss: Option<String>,
        /// Explicit upscaler backend (`auto`, `dlss`, `fsr`, `dittosr`, `off`).
        #[arg(long, value_name = "BACKEND")]
        upscaler: Option<String>,
        /// Frame generation backend (`auto`, `dlss`, `fsr`, `fsr4`, `mvfg`, `ditto`).
        #[arg(long, value_name = "TYPE")]
        fg_type: Option<String>,
        /// Frame generation multiplier (`0` off, `2`..=`6`).
        #[arg(long, value_name = "MULT")]
        framegen: Option<u32>,
        /// Frame-rate cap (`30`, `40`, `60`, or `1000` uncapped).
        #[arg(long, value_name = "FPS")]
        fps: Option<u32>,
        /// Native 1:1 mouse aim flag (enabled by default; accepted for launcher compatibility).
        #[arg(long)]
        native_mouse: bool,
        /// The title's budget for streamed memory (texture levels and
        /// geometry) in MB, in place of the one it sets for the console it
        /// sees: for a card with less memory than that console.
        #[arg(long, value_name = "MB", value_parser = parse_budget_mb)]
        stream_budget: Option<u64>,
        /// The budget of the card's memory the layer goes by, in MB, in
        /// place of the system's where it is lower.
        #[arg(long, value_name = "MB", value_parser = parse_budget_mb)]
        card_budget: Option<u64>,
        /// Arguments for the title, after `--`.
        #[arg(last = true)]
        title_args: Vec<String>,
    },
    /// Translate shaders and pre-compile host pipelines for smoother first gameplay.
    Preload {
        paths: Vec<PathBuf>,
        /// Worker threads (default: every logical core).
        #[arg(long)]
        jobs: Option<usize>,
        /// Warm used pipelines (accepted for launcher compatibility).
        #[arg(long, conflicts_with = "all")]
        used: bool,
        /// Warm all pipelines (accepted for launcher compatibility).
        #[arg(long, conflicts_with = "used")]
        all: bool,
    },
    /// Clear compiled shader translations and host pipeline blobs from the cache.
    ClearShaders,
    /// Fetch NVIDIA Streamline, DLSS, and DLSS-G libraries from NVIDIA's GitHub.
    #[cfg(windows)]
    GetDlss,
    /// Fetch AMD FidelityFX DX12 upscaler and frame generation libraries from AMD's GitHub.
    #[cfg(windows)]
    GetFsr,
    /// Fetch Microsoft's D3D12 Agility SDK (`D3D12Core.dll`) from NuGet for Windows 10 SM 6.6.
    #[cfg(windows)]
    GetD3d12,
    /// Fetch MFG Unlocker (`MFGUnlocker.dll`) into `%LOCALAPPDATA%\victory\mfg-unlocker`.
    #[cfg(windows)]
    GetMfg,
    /// Show the paths the environment gives (`VICTORY_GAME_DIR`,
    /// `VICTORY_CACHE_DIR`, `VICTORY_DATA_DIR`) and check them.
    Config,
    /// Bundle the latest logs and settings into a ZIP. Review it for personal information before sharing.
    ZipLogs,
    /// Inspect or set NVIDIA's shader heap (driver setting `0x001ABC0F`) to
    /// 1024 or 2048 MiB to prevent `0x887A0005` Device Lost crashes.
    #[cfg(windows)]
    NvProfile {
        /// Set the shader heap to 1024 or 2048 MiB (requires Administrator).
        #[arg(long, value_name = "MB")]
        mb: Option<u32>,
        /// Remove the "VIctory (shader heap)" profile (requires Administrator).
        #[arg(long, conflicts_with_all = ["mb", "exes"])]
        remove: bool,
        /// Show current NVIDIA shader heap profile status.
        #[arg(long, conflicts_with_all = ["mb", "remove"])]
        status: bool,
        /// Extra executable names to include alongside `victory.exe`.
        #[arg(long = "exe", value_name = "EXE")]
        exes: Vec<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Unimplemented {
    Trap,
    Zero,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Console {
    SeriesX,
    SeriesS,
}

const MAX_BUDGET_MB: u64 = 1_048_576;

fn parse_budget_mb(value: &str) -> Result<u64, String> {
    let mb = value
        .parse::<u64>()
        .map_err(|_| format!("budget must be a positive integer in MB (1..={MAX_BUDGET_MB})"))?;
    if (1..=MAX_BUDGET_MB).contains(&mb) {
        Ok(mb)
    } else {
        Err(format!(
            "budget must be a positive integer in MB (1..={MAX_BUDGET_MB})"
        ))
    }
}

fn run_title(
    exe: PathBuf,
    unimplemented: Unimplemented,
    strict: bool,
    execute: bool,
    console: Option<Console>,
    stream_budget: Option<u64>,
    card_budget: Option<u64>,
    title_args: Vec<String>,
) -> Result<()> {
    let exe = std::path::absolute(&exe).unwrap_or(exe);
    if execute {
        agility::ensure_for_play();
    }
    // Save the real profile name, then apply the mod alias before querying
    // the driver. Loading `nvapi64.dll` can pull in a `winmm.dll` proxy beside
    // `victory.exe` as its own dependency. A proxy or mod reads the process'
    // name once, in its `DllMain`, so `VICTORY_HOST_NAME` (see `host_name::apply`)
    // has to be in place by then, or a patch gated on that name stays off.
    #[cfg(windows)]
    let own = nvprofile::own_name();
    let host = execute.then(host_name::apply);
    #[cfg(windows)]
    let heap = nvprofile::query_heap_mb(&own);
    #[cfg(windows)]
    if execute && heap.is_some_and(|h| h.is_none_or(|mb| mb < 1024)) {
        let names = nvprofile::exe_names(Some(&own), &[]);
        let _ = nvprofile::try_auto_install_if_elevated(2048, &names);
    }
    #[cfg(not(windows))]
    let heap = None;
    victory_hle::settings::shader_heap_is(heap);
    // The start options chosen in the settings menu, where the
    // environment and the command line leave them.
    let (stream_budget, card_budget) = run::menu_choices(&exe, stream_budget, card_budget);
    #[cfg(windows)]
    if execute {
        sdks::ensure_dlss_for_play(&exe);
    }
    if let Some(host) = host {
        advisor::check(heap);
        mods::load_all(host);
    }
    run::run(
        &exe,
        unimplemented,
        strict,
        execute,
        console,
        stream_budget,
        card_budget,
        &title_args,
    )
}

fn locate_game_exe(
    explicit: Option<PathBuf>,
    cwd_exe: &std::path::Path,
    own_dir_exe: Option<&std::path::Path>,
    config_game_dir: Option<&std::path::Path>,
    fallback_exe: &std::path::Path,
) -> Result<PathBuf> {
    if let Some(exe) = explicit {
        return Ok(exe);
    }
    if let Some(p) = own_dir_exe.filter(|p| p.is_file()) {
        return Ok(p.to_path_buf());
    }
    if cwd_exe.is_file() {
        return Ok(cwd_exe.to_path_buf());
    }
    if let Some(p) = config_game_dir
        .map(|d| d.join("game_scarlett_master.exe"))
        .filter(|p| p.is_file())
    {
        return Ok(p);
    }
    if fallback_exe.is_file() {
        return Ok(fallback_exe.to_path_buf());
    }
    anyhow::bail!(
        "could not locate game_scarlett_master.exe (checked beside victory.exe, ./game_scarlett_master.exe, VICTORY_GAME_DIR, and {}); pass an explicit path or use `victory run <exe> --execute`",
        fallback_exe.display()
    )
}

fn find_game_exe(explicit: Option<PathBuf>) -> Result<PathBuf> {
    let found = if explicit.is_some() {
        locate_game_exe(
            explicit,
            std::path::Path::new("game_scarlett_master.exe"),
            None,
            None,
            std::path::Path::new(r"C:\Users\Mahan\Downloads\GTA6.Xbox.v1.0.2.1-CYBERLEEK\game_scarlett_master.exe"),
        )?
    } else {
        let own_dir_exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("game_scarlett_master.exe")));
        let config_game_dir = victory_core::Config::load()?.game_dir;
        locate_game_exe(
            None,
            std::path::Path::new("game_scarlett_master.exe"),
            own_dir_exe.as_deref(),
            config_game_dir.as_deref(),
            std::path::Path::new(r"C:\Users\Mahan\Downloads\GTA6.Xbox.v1.0.2.1-CYBERLEEK\game_scarlett_master.exe"),
        )?
    };
    Ok(std::path::absolute(&found).unwrap_or(found))
}

fn main() -> Result<()> {
    agility::choose();
    victory_core::logging::init();
    victory_tracy::thread_name("victory-main");
    victory_tracy::wait_for_profiler();
    let cli = Cli::parse();
    victory_core::i18n::initialize(cli.lang.as_deref());
    match cli.command {
        None => {
            let exe = find_game_exe(None)?;
            run_title(exe, Unimplemented::Trap, false, true, None, None, None, Vec::new())
        }
        Some(Command::Play {
            exe,
            console,
            series_s,
            res,
            dlss,
            upscaler,
            fg_type,
            framegen,
            fps,
            native_mouse,
            stream_budget,
            card_budget,
            title_args,
        }) => {
            sdks::apply_legacy_play_flags(&sdks::LegacyPlayFlags {
                res,
                dlss,
                upscaler,
                fg_type,
                framegen,
                fps,
                native_mouse,
            });
            let resolved_console = console.or_else(|| series_s.then_some(Console::SeriesS));
            let exe = find_game_exe(exe)?;
            run_title(
                exe,
                Unimplemented::Trap,
                false,
                true,
                resolved_console,
                stream_budget,
                card_budget,
                title_args,
            )
        }
        Some(Command::Preload {
            paths,
            jobs,
            used: _,
            all: _,
        }) => sdks::preload(paths, jobs),
        Some(Command::ClearShaders) => sdks::clear_shaders(),
        #[cfg(windows)]
        Some(Command::GetDlss) => sdks::get_dlss(),
        #[cfg(windows)]
        Some(Command::GetFsr) => sdks::get_fsr(),
        #[cfg(windows)]
        Some(Command::GetD3d12) => sdks::get_d3d12(),
        #[cfg(windows)]
        Some(Command::GetMfg) => sdks::get_mfg(),
        Some(Command::Inspect {
            file,
            imports,
            exports,
        }) => inspect::run(&file, imports, exports),
        Some(Command::Census {
            paths,
            strict,
            missing,
        }) => census::run(paths, strict, missing),
        Some(Command::LibExports { lib, list }) => inspect::lib_exports(&lib, list),
        Some(Command::ShaderInfo {
            paths,
            verbose,
            disasm,
        }) => shader::run(paths, verbose || disasm, disasm),
        Some(Command::Translate {
            paths,
            validate,
            pipelines,
            list,
            jobs,
        }) => {
            // `VICTORY_VIEW_LIMIT=<null slot>`: translate as on a host whose view heap is capped
            // there, with the end of the title's slots that follows from it.
            let view_limit = victory_core::switch::env("VICTORY_VIEW_LIMIT");
            if let Some(n) = view_limit_from_env(view_limit.as_deref()) {
                victory_hle::translate_as_host(n);
            }
            translate::run(paths, validate, pipelines, list, jobs.map(std::num::NonZeroUsize::get))
        }
        Some(Command::Run {
            exe,
            unimplemented,
            strict,
            execute,
            console,
            stream_budget,
            card_budget,
            title_args,
        }) => run_title(
            exe,
            unimplemented,
            strict,
            execute,
            console,
            stream_budget,
            card_budget,
            title_args,
        ),
        Some(Command::Config) => show_config(),
        Some(Command::ZipLogs) => ziplogs::run(),
        #[cfg(windows)]
        Some(Command::NvProfile {
            mb,
            remove,
            status: _,
            exes,
        }) => {
            let names = nvprofile::exe_names(Some(&nvprofile::own_name()), &exes);
            if remove {
                nvprofile::remove()
            } else if let Some(mb) = mb {
                nvprofile::install(mb, &names)
            } else {
                nvprofile::status(&names)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{describe_game_dir, parse_budget_mb, Cli};
    use clap::Parser;
    use std::path::PathBuf;

    #[test]
    fn budget_parser_accepts_positive_values_without_shift_overflow() {
        assert_eq!(parse_budget_mb("1").unwrap(), 1);
        assert_eq!(parse_budget_mb("1048576").unwrap(), 1_048_576);
        assert!(parse_budget_mb("0").is_err());
        assert!(parse_budget_mb("1048577").is_err());
        assert!(parse_budget_mb("18446744073709551615").is_err());
    }

    #[test]
    fn run_budgets_reject_zero_and_values_above_one_tib() {
        for option in ["--stream-budget", "--card-budget"] {
            for value in ["0", "1048577"] {
                let parsed = Cli::try_parse_from(["victory", "run", "game.exe", option, value]);
                assert!(parsed.is_err(), "{option} {value} should be rejected");
            }
        }
        assert!(Cli::try_parse_from([
            "victory",
            "run",
            "game.exe",
            "--stream-budget",
            "1048576",
            "--card-budget",
            "1"
        ])
        .is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn nv_profile_remove_rejects_install_and_executable_arguments() {
        for args in [["--mb", "1024"], ["--exe", "other.exe"]] {
            let parsed = Cli::try_parse_from(["victory", "nv-profile", "--remove", args[0], args[1]]);
            assert_eq!(
                parsed.err().unwrap().kind(),
                clap::error::ErrorKind::ArgumentConflict
            );
        }
        assert!(Cli::try_parse_from(["victory", "nv-profile", "--remove"]).is_ok());
        assert!(
            Cli::try_parse_from(["victory", "nv-profile", "--mb", "1024", "--exe", "other.exe"])
                .is_ok()
        );
        assert!(Cli::try_parse_from(["victory"]).unwrap().command.is_none());
        assert!(Cli::try_parse_from(["victory", "play"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "victory",
                "play",
                "game_scarlett_master.exe",
                "--series-s",
                "--res",
                "1440",
                "--dlss",
                "quality",
                "--upscaler",
                "dlss",
                "--fg-type",
                "mvfg",
                "--fps",
                "1000",
                "--framegen",
                "3",
                "--native-mouse",
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["victory", "preload", "C:\\Games\\GTA-VI"]).is_ok());
        assert!(Cli::try_parse_from(["victory", "clear-shaders"]).is_ok());
        assert!(Cli::try_parse_from(["victory", "get-dlss"]).is_ok());
        assert!(Cli::try_parse_from(["victory", "get-fsr"]).is_ok());
        assert!(Cli::try_parse_from(["victory", "get-d3d12"]).is_ok());
        assert!(Cli::try_parse_from(["victory", "get-mfg"]).is_ok());
        let names = crate::nvprofile::exe_names(None, &[]);
        assert!(names.iter().any(|n| n.eq_ignore_ascii_case("victory.exe")));
        assert!(names.iter().any(|n| n.eq_ignore_ascii_case("dxhost64.exe")));
        assert!(Cli::try_parse_from(["victory", "nv-profile", "--status"]).is_ok());
        assert!(Cli::try_parse_from(["victory", "nv-profile"]).is_ok());
    }

    #[test]
    fn locate_game_exe_checks_all_candidates_in_order() {
        let root = std::env::temp_dir().join(format!("victory-locate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cwd = root.join("cwd");
        let own = root.join("own");
        let cfg = root.join("cfg");
        let fallback = root.join("fallback");
        for d in [&cwd, &own, &cfg, &fallback] {
            std::fs::create_dir_all(d).unwrap();
        }
        let cwd_exe = cwd.join("game_scarlett_master.exe");
        let own_exe = own.join("game_scarlett_master.exe");
        let cfg_exe = cfg.join("game_scarlett_master.exe");
        let fallback_exe = fallback.join("game_scarlett_master.exe");

        // Explicit wins even if nothing else exists.
        assert_eq!(
            super::locate_game_exe(Some(PathBuf::from("custom.exe")), &cwd_exe, Some(&own_exe), Some(&cfg), &fallback_exe).unwrap(),
            PathBuf::from("custom.exe")
        );
        // None present -> error.
        assert!(super::locate_game_exe(None, &cwd_exe, Some(&own_exe), Some(&cfg), &fallback_exe).is_err());

        // Fallback works when only fallback exists.
        std::fs::write(&fallback_exe, b"fb").unwrap();
        assert_eq!(
            super::locate_game_exe(None, &cwd_exe, Some(&own_exe), Some(&cfg), &fallback_exe).unwrap(),
            fallback_exe
        );
        // Config game_dir beats fallback.
        std::fs::write(&cfg_exe, b"cfg").unwrap();
        assert_eq!(
            super::locate_game_exe(None, &cwd_exe, Some(&own_exe), Some(&cfg), &fallback_exe).unwrap(),
            cfg_exe
        );
        // Current directory beats config game_dir.
        std::fs::write(&cwd_exe, b"cwd").unwrap();
        assert_eq!(
            super::locate_game_exe(None, &cwd_exe, Some(&own_exe), Some(&cfg), &fallback_exe).unwrap(),
            cwd_exe
        );
        // Beside exe beats current directory, config game_dir, and fallback.
        std::fs::write(&own_exe, b"own").unwrap();
        assert_eq!(
            super::locate_game_exe(None, &cwd_exe, Some(&own_exe), Some(&cfg), &fallback_exe).unwrap(),
            own_exe
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn config_distinguishes_a_game_file_from_its_directory() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        assert_eq!(describe_game_dir(Some(dir)), dir.display().to_string());
        assert!(describe_game_dir(Some(&dir.join("Cargo.toml"))).contains("expected a directory"));
    }
}

fn describe_game_dir(path: Option<&std::path::Path>) -> String {
    match path {
        Some(p) if p.is_dir() => p.display().to_string(),
        Some(p) if p.is_file() => format!("{}  (expected a directory, got a file)", p.display()),
        Some(p) => format!("{}  (does not exist)", p.display()),
        None => "(not set)".to_owned(),
    }
}

fn show_config() -> Result<()> {
    let cfg = victory_core::Config::load()?;
    let game = describe_game_dir(cfg.game_dir.as_deref());
    let tag = victory_core::i18n::language();
    let lang_name = victory_core::i18n::language_name(tag).unwrap_or(tag);
    println!("language          : {tag} ({lang_name})");
    println!("VICTORY_GAME_DIR  : {game}");
    println!("VICTORY_CACHE_DIR : {}", cfg.cache_dir.display());
    println!("VICTORY_DATA_DIR  : {}", cfg.data_dir.display());
    for p in cfg.game_dir.iter().chain([&cfg.cache_dir, &cfg.data_dir]) {
        if let Err(e) = victory_core::ensure_outside_repo(p) {
            println!("POLICY VIOLATION: {e}");
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn translate_requires_a_positive_worker_count() {
    let zero = Cli::try_parse_from(["victory", "translate", "--jobs", "0"]);
    assert_eq!(zero.err().unwrap().kind(), clap::error::ErrorKind::ValueValidation);
    assert!(Cli::try_parse_from(["victory", "translate", "--jobs", "1"]).is_ok());
    assert!(Cli::try_parse_from(["victory", "translate"]).is_ok());
}

/// Paths given on the command line, or the game directory (`VICTORY_GAME_DIR`).
pub(crate) fn default_paths(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    use anyhow::Context;

    let paths = if paths.is_empty() {
        vec![victory_core::Config::load()?.game_dir.context("no paths given and VICTORY_GAME_DIR is not set")?]
    } else {
        paths
    };
    for root in &paths {
        std::fs::metadata(root).with_context(|| format!("opening scan root {}", root.display()))?;
    }
    Ok(paths)
}

#[cfg(test)]
#[test]
fn scans_report_a_missing_root_even_when_another_exists() {
    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let missing = file.join("missing");
    assert!(default_paths(vec![file.clone()]).is_ok());
    let err = default_paths(vec![file, missing.clone()]).unwrap_err();
    assert!(err.to_string().contains(&*missing.to_string_lossy()));
}

/// Parses the diagnostic null-slot override. Trim shell-added whitespace, as other VIctory-MA switches do.
fn view_limit_from_env(value: Option<&str>) -> Option<u32> {
    value.and_then(|value| value.trim().parse().ok())
}

#[cfg(test)]
mod view_limit_tests {
    use super::view_limit_from_env;

    #[test]
    fn view_limit_accepts_shell_whitespace() {
        assert_eq!(view_limit_from_env(Some(" 1024 ")), Some(1024));
        assert_eq!(view_limit_from_env(Some("1024 ")), Some(1024));
        assert_eq!(view_limit_from_env(Some("\t1024\n")), Some(1024));
    }

    #[test]
    fn view_limit_ignores_missing_or_invalid_values() {
        for value in [None, Some(""), Some("   "), Some("abc"), Some("4294967296")] {
            assert_eq!(view_limit_from_env(value), None, "{value:?}");
        }
    }
}
