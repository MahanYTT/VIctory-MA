//! `victory`: the VIctory-MA command-line front end.
//!
//! Every command reads the user's own files and writes only to stdout or to
//! the user's cache directory (outside the repository).

mod advisor;
mod agility;
mod census;
mod copyback;
mod fgtools;
mod header;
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
mod recommend;
mod run;
mod sdks;
mod shader;
mod startup_report;
mod subrender;
mod translate;
mod ziplogs;

use std::path::{Path, PathBuf};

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

/// mimalloc v3 commit tuning: purge freed pages after 200 ms instead of v3's
/// 1000 ms default and commit page memory on demand to reduce process commit.
/// Enum ids of `mi_option_e` in `mimalloc` 0.1.52 / `libmimalloc-sys` 0.1.49:
/// `mi_option_purge_delay` = 15, `mi_option_page_commit_on_demand` = 40.
#[cfg(windows)]
const MI_OPTION_PURGE_DELAY: i32 = 15;
#[cfg(windows)]
const MI_OPTION_PAGE_COMMIT_ON_DEMAND: i32 = 40;

#[cfg(windows)]
unsafe extern "C" {
    fn mi_option_set_default(option: i32, value: std::ffi::c_long);
}

/// Applies mimalloc v3 defaults while allowing `MIMALLOC_PURGE_DELAY` and
/// `MIMALLOC_PAGE_COMMIT_ON_DEMAND` environment overrides to win.
#[cfg(windows)]
fn tune_allocator() {
    // SAFETY: writes mimalloc's option table for valid v3 option ids only.
    unsafe {
        mi_option_set_default(MI_OPTION_PURGE_DELAY, 200);
        mi_option_set_default(MI_OPTION_PAGE_COMMIT_ON_DEMAND, 1);
    }
}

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
        /// Shorthand for `--console series-s`.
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
    /// Show the settings that work best on this PC (card, memory, processor,
    /// display) beside what is set now, each with its reason. Changes nothing
    /// unless `--apply` is given.
    Recommend {
        /// The title's executable or folder (default: `VICTORY_GAME_DIR`).
        exe: Option<PathBuf>,
        /// Write the recommended lines to `settings.ini` and the menu's file.
        #[arg(long)]
        apply: bool,
    },
    /// Bundle the latest logs and settings into a ZIP. Review it for personal information before sharing.
    ZipLogs,
    /// Report startup timings from the latest play.log without starting the game.
    StartupReport {
        /// Use a specific log instead of looking in the usual logs folders.
        #[arg(long, value_name = "FILE")]
        log: Option<PathBuf>,
    },
    /// Inspect or configure NVIDIA's driver profile for victory: shader heap
    /// (`0x001ABC0F`), isolated DXCache directory (`0x00199FFF`), and shader
    /// disk-cache size cap (`0x00AC8497`).
    #[cfg(windows)]
    NvProfile {
        /// Set the shader heap to 1024 or 2048 MiB (requires Administrator).
        #[arg(long, value_name = "MB")]
        mb: Option<u32>,
        /// Isolate NVIDIA's DXCache (`0x00199FFF`) into `<cache_dir>/nv-dxcache` (requires Administrator).
        #[arg(long, conflicts_with = "dxcache_dir")]
        isolate_dxcache: bool,
        /// Isolate NVIDIA's DXCache (`0x00199FFF`) into a specific local directory (requires Administrator).
        #[arg(long, value_name = "DIR", conflicts_with = "isolate_dxcache")]
        dxcache_dir: Option<PathBuf>,
        /// Set per-profile NVIDIA shader disk-cache cap (`0x00AC8497`): 4096..=1048576 MiB or `unlimited` (requires Administrator).
        #[arg(long, value_name = "MB|unlimited", value_parser = nvprofile::parse_dxcache_mb)]
        dxcache_mb: Option<u32>,
        /// Also apply settings to an existing non-VIctory NVIDIA profile if an executable already belongs to one.
        #[arg(long)]
        allow_existing_profile: bool,
        /// Remove the "VIctory (shader heap)" profile (requires Administrator).
        #[arg(long, conflicts_with_all = ["mb", "isolate_dxcache", "dxcache_dir", "dxcache_mb", "allow_existing_profile", "status", "exes"])]
        remove: bool,
        /// Show current NVIDIA profile and DXCache status.
        #[arg(long, conflicts_with_all = ["mb", "isolate_dxcache", "dxcache_dir", "dxcache_mb", "allow_existing_profile", "remove"])]
        status: bool,
        /// Extra executables to check by name or full path; write options install by basename.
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
    header::print(&run_options(
        unimplemented,
        strict,
        execute,
        console,
        stream_budget,
        card_budget,
        title_args.len(),
    ));
    let exe = std::path::absolute(&exe).unwrap_or(exe);
    if execute {
        agility::ensure_for_play();
    }
    // Save the real executable path, then apply the mod alias before querying
    // the driver. Loading `nvapi64.dll` can pull in a `winmm.dll` proxy beside
    // `victory.exe` as its own dependency. A proxy or mod reads the process'
    // name once, in its `DllMain`, so `VICTORY_HOST_NAME` (see `host_name::apply`)
    // has to be in place by then, or a patch gated on that name stays off.
    #[cfg(windows)]
    let own_name = nvprofile::own_name();
    #[cfg(windows)]
    let own = nvprofile::own_path();
    #[cfg(windows)]
    let own_exe = own
        .as_ref()
        .ok()
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok());
    #[cfg(not(windows))]
    let own_exe: Option<PathBuf> = None;
    let host = execute.then(host_name::apply);
    #[cfg(windows)]
    let mut read = nvprofile::startup_heap(own);
    #[cfg(windows)]
    if execute && read.is_some_and(|(h, _)| h.is_none_or(|mb| mb < 1024)) {
        let names = nvprofile::exe_names(Some(&own_name), &[]);
        if let Some(installed_mb) = nvprofile::try_auto_install_if_elevated(2048, &names) {
            read = Some((Some(installed_mb), true));
        }
    }
    #[cfg(not(windows))]
    let read: Option<(Option<u32>, bool)> = None;
    victory_hle::settings::shader_heap_is(read.map(|(mb, _)| mb));
    // The start options chosen in the settings menu, where the
    // environment and the command line leave them.
    let (stream_budget, card_budget) = run::menu_choices(&exe, stream_budget, card_budget);
    #[cfg(windows)]
    if execute {
        sdks::ensure_dlss_for_play(&exe);
    }
    if let Some(host) = host {
        advisor::check(
            read.map(|(mb, _)| mb),
            own_exe.as_deref(),
        );
        mods::load_all(host, exe.parent());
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

fn default_downloads_game_exe() -> PathBuf {
    let base = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("Downloads")
        .join("GTA6.Xbox.v1.0.2.1-CYBERLEEK")
        .join("game_scarlett_master.exe")
}

fn find_game_exe(explicit: Option<PathBuf>) -> Result<PathBuf> {
    let fallback = default_downloads_game_exe();
    let found = if explicit.is_some() {
        locate_game_exe(
            explicit,
            std::path::Path::new("game_scarlett_master.exe"),
            None,
            None,
            &fallback,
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
            &fallback,
        )?
    };
    Ok(std::path::absolute(&found).unwrap_or(found))
}

fn main() -> Result<()> {
    #[cfg(windows)]
    tune_allocator();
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
        Some(Command::Recommend { exe, apply }) => {
            #[cfg(windows)]
            let heap = nvprofile::startup_heap(nvprofile::own_path()).map(|(mb, _)| mb);
            #[cfg(not(windows))]
            let heap = None;
            recommend::run(exe.as_deref(), apply, heap)
        }
        Some(Command::Config) => show_config(),
        Some(Command::ZipLogs) => ziplogs::run(),
        Some(Command::StartupReport { log }) => startup_report::run(log),
        #[cfg(windows)]
        Some(Command::NvProfile {
            mb,
            isolate_dxcache,
            dxcache_dir,
            dxcache_mb,
            allow_existing_profile,
            remove,
            status: _,
            exes,
        }) => {
            if remove {
                nvprofile::remove()
            } else if mb.is_some()
                || isolate_dxcache
                || dxcache_dir.is_some()
                || dxcache_mb.is_some()
                || allow_existing_profile
            {
                let dxcache_dir = if isolate_dxcache {
                    Some(nvprofile::prepare_dxcache_dir(
                        &nvprofile::default_dxcache_dir()?,
                    )?)
                } else if let Some(dir) = dxcache_dir {
                    Some(nvprofile::prepare_dxcache_dir(&dir)?)
                } else {
                    None
                };
                let opts = nvprofile::InstallOptions {
                    heap_mb: mb,
                    dxcache_dir,
                    dxcache_mb,
                    allow_existing_profile,
                };
                let names = nvprofile::exe_names(Some(&nvprofile::own_name()), &exes);
                nvprofile::install(&opts, &names)
            } else {
                nvprofile::status(&exes)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{describe_game_dir, parse_budget_mb, title_profile_paths, Cli};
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
        for extra in [
            vec!["--mb", "1024"],
            vec!["--isolate-dxcache"],
            vec!["--dxcache-dir", r"C:\cache\nv"],
            vec!["--dxcache-mb", "unlimited"],
            vec!["--allow-existing-profile"],
            vec!["--exe", "other.exe"],
        ] {
            let mut argv = vec!["victory", "nv-profile", "--remove"];
            argv.extend(extra);
            let parsed = Cli::try_parse_from(argv);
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

    #[cfg(windows)]
    #[test]
    fn nv_profile_dxcache_flags_validate_combinations_and_caps() {
        let conflict = Cli::try_parse_from([
            "victory",
            "nv-profile",
            "--isolate-dxcache",
            "--dxcache-dir",
            r"C:\cache\nv",
        ]);
        assert_eq!(
            conflict.err().unwrap().kind(),
            clap::error::ErrorKind::ArgumentConflict
        );

        for bad_cap in ["0", "1024", "4095", "1048577"] {
            let parsed = Cli::try_parse_from(["victory", "nv-profile", "--dxcache-mb", bad_cap]);
            assert_eq!(
                parsed.err().unwrap().kind(),
                clap::error::ErrorKind::ValueValidation,
                "cap {bad_cap} should be rejected"
            );
        }

        for ok_argv in [
            vec!["victory", "nv-profile", "--isolate-dxcache"],
            vec!["victory", "nv-profile", "--dxcache-dir", r"C:\cache\nv"],
            vec!["victory", "nv-profile", "--dxcache-mb", "unlimited"],
            vec!["victory", "nv-profile", "--dxcache-mb", "16384"],
            vec![
                "victory",
                "nv-profile",
                "--mb",
                "2048",
                "--isolate-dxcache",
                "--dxcache-mb",
                "unlimited",
            ],
            vec![
                "victory",
                "nv-profile",
                "--isolate-dxcache",
                "--allow-existing-profile",
            ],
            vec![
                "victory",
                "nv-profile",
                "--mb",
                "2048",
                "--allow-existing-profile",
            ],
        ] {
            assert!(Cli::try_parse_from(ok_argv.clone()).is_ok(), "{ok_argv:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn nv_profile_allow_existing_profile_flag_defaults_false_and_parses_opt_in() {
        let default_cli = Cli::try_parse_from(["victory", "nv-profile", "--isolate-dxcache"]).unwrap();
        match default_cli.command {
            Some(super::Command::NvProfile {
                isolate_dxcache,
                allow_existing_profile,
                ..
            }) => {
                assert!(isolate_dxcache);
                assert!(!allow_existing_profile);
            }
            _ => panic!("expected NvProfile command"),
        }

        let opted_in = Cli::try_parse_from([
            "victory",
            "nv-profile",
            "--mb",
            "2048",
            "--isolate-dxcache",
            "--allow-existing-profile",
        ])
        .unwrap();
        match opted_in.command {
            Some(super::Command::NvProfile {
                mb,
                isolate_dxcache,
                allow_existing_profile,
                ..
            }) => {
                assert_eq!(mb, Some(2048));
                assert!(isolate_dxcache);
                assert!(allow_existing_profile);
            }
            _ => panic!("expected NvProfile command"),
        }

        let conflict = Cli::try_parse_from([
            "victory",
            "nv-profile",
            "--remove",
            "--allow-existing-profile",
        ]);
        assert_eq!(
            conflict.err().unwrap().kind(),
            clap::error::ErrorKind::ArgumentConflict
        );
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

    #[test]
    fn config_resolves_title_specific_save_and_storage_paths() {
        let data_dir = std::path::PathBuf::from("data");
        let manifest = "<Game><TitleId>7952987A</TitleId></Game>";
        let (title_id, profile, saves, storage) =
            title_profile_paths(&data_dir, manifest).expect("manifest has a title id");
        assert_eq!(title_id, 0x7952_987A);
        assert_eq!(profile, data_dir.join("7952987A"));
        assert_eq!(saves, profile.join("saves"));
        assert_eq!(storage, profile.join("storage"));
    }

    #[test]
    fn config_does_not_guess_save_paths_without_a_title_id() {
        assert!(title_profile_paths(std::path::Path::new("data"), "<Game/>").is_none());
    }
}

/// `victory run`'s options in words, for the log's `launch` line: the ones
/// given, without the title's path or its arguments' text.
fn run_options(
    unimplemented: Unimplemented,
    strict: bool,
    execute: bool,
    console: Option<Console>,
    stream_budget: Option<u64>,
    card_budget: Option<u64>,
    title_args: usize,
) -> String {
    let mut options = Vec::new();
    match console {
        Some(Console::SeriesX) => options.push("--console series-x".to_owned()),
        Some(Console::SeriesS) => options.push("--console series-s".to_owned()),
        None => options.push("no --console (the settings menu's choice, else Series X)".to_owned()),
    }
    if execute {
        options.push("--execute".to_owned());
    }
    if strict {
        options.push("--strict".to_owned());
    }
    if matches!(unimplemented, Unimplemented::Zero) {
        options.push("--unimplemented zero".to_owned());
    }
    if let Some(mb) = stream_budget {
        options.push(format!("--stream-budget {mb}"));
    }
    if let Some(mb) = card_budget {
        options.push(format!("--card-budget {mb}"));
    }
    if title_args > 0 {
        options.push(format!("{title_args} arguments for the title"));
    }
    options.join(" ")
}

#[cfg(test)]
#[test]
fn run_options_are_said_without_the_titles_path() {
    assert_eq!(
        run_options(Unimplemented::Trap, false, true, Some(Console::SeriesS), None, Some(6144), 0),
        "--console series-s --execute --card-budget 6144"
    );
    assert_eq!(
        run_options(Unimplemented::Zero, true, false, None, Some(2500), None, 2),
        "no --console (the settings menu's choice, else Series X) --strict --unimplemented zero --stream-budget 2500 2 arguments for the title"
    );
}

fn describe_game_dir(path: Option<&std::path::Path>) -> String {
    match path {
        Some(p) if p.is_dir() => p.display().to_string(),
        Some(p) if p.is_file() => format!("{}  (expected a directory, got a file)", p.display()),
        Some(p) => format!("{}  (does not exist)", p.display()),
        None => "(not set)".to_owned(),
    }
}

fn title_profile_paths(
    data_dir: &Path,
    manifest: &str,
) -> Option<(u32, PathBuf, PathBuf, PathBuf)> {
    let title_id = victory_hle::runtime::Title::from_manifest(manifest).id;
    (title_id != 0).then(|| {
        let profile = data_dir.join(format!("{title_id:08X}"));
        (
            title_id,
            profile.clone(),
            profile.join("saves"),
            profile.join("storage"),
        )
    })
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
    let title_paths = cfg
        .game_dir
        .as_deref()
        .and_then(|dir| std::fs::read_to_string(dir.join("MicrosoftGame.config")).ok())
        .and_then(|manifest| title_profile_paths(&cfg.data_dir, &manifest));
    if let Some((title_id, profile, saves, storage)) = title_paths {
        println!("title_id    : {title_id:08X}");
        println!("profile_dir : {}", profile.display());
        println!("saves_dir   : {}", saves.display());
        println!("storage_dir : {}", storage.display());
    } else {
        println!(
            "save_paths  : (unresolved; VICTORY_GAME_DIR must contain MicrosoftGame.config with Game/TitleId)"
        );
    }
    // The pipeline folder as `victory run` picks it (`run::pipelines_dir`),
    // shown without making it. Its settings file is the title's, named by
    // the game folder's manifest.
    let settings = cfg.game_dir.as_deref().and_then(|game| {
        let manifest = std::fs::read_to_string(game.join("MicrosoftGame.config")).ok()?;
        let title = victory_hle::runtime::Title::from_manifest(&manifest);
        Some(cfg.data_dir.join(format!("{:08X}", title.id)).join("settings.ini"))
    });
    let setting = settings.as_deref().and_then(|s| victory_hle::settings::layer_value(s, "pipeline_cache_dir"));
    let env = std::env::var_os("VICTORY_PIPELINE_CACHE_DIR");
    let (pipelines, from) = pipelines_shown(&cfg.cache_dir, env.as_deref(), setting.as_deref(), settings.as_deref());
    println!("pipelines   : {}  ({from})", pipelines.display());
    for p in cfg.game_dir.iter().chain([&cfg.cache_dir, &cfg.data_dir, &pipelines]) {
        if let Err(e) = victory_core::ensure_outside_repo(p) {
            println!("POLICY VIOLATION: {e}");
        }
    }
    Ok(())
}

/// The pipeline folder `victory run` uses and what chose it
/// (`victory_core::config::pipelines_override`: the environment's, then the
/// title's settings file `settings`, else the cache's `pipelines`).
fn pipelines_shown(
    cache_dir: &std::path::Path,
    env: Option<&std::ffi::OsStr>,
    setting: Option<&str>,
    settings: Option<&std::path::Path>,
) -> (std::path::PathBuf, String) {
    use victory_core::config::{PipelinesFrom, pipelines_override};
    match pipelines_override(env, setting) {
        Some((dir, PipelinesFrom::Env)) => (dir, "from VICTORY_PIPELINE_CACHE_DIR".to_owned()),
        Some((dir, PipelinesFrom::Settings)) => (
            dir,
            format!("from pipeline_cache_dir in {}", settings.map_or("settings.ini".into(), |s| s.display().to_string())),
        ),
        None => (cache_dir.join("pipelines"), "the cache's pipelines folder, the default".to_owned()),
    }
}

#[cfg(test)]
#[test]
fn config_shows_the_pipeline_folder_run_uses() {
    use std::ffi::OsStr;
    use std::path::Path;
    let cache = Path::new(r"D:\cache");
    let ini = Path::new(r"D:\data\7952987A\settings.ini");
    let (dir, from) = pipelines_shown(cache, Some(OsStr::new(r"E:\pc")), Some(r"F:\pc"), Some(ini));
    assert_eq!((dir.as_path(), from.as_str()), (Path::new(r"E:\pc"), "from VICTORY_PIPELINE_CACHE_DIR"));
    let (dir, from) = pipelines_shown(cache, Some(OsStr::new("")), Some(r"F:\pc"), Some(ini));
    assert_eq!(dir, Path::new(r"F:\pc"));
    assert_eq!(from, r"from pipeline_cache_dir in D:\data\7952987A\settings.ini");
    let (dir, from) = pipelines_shown(cache, None, None, Some(ini));
    assert_eq!((dir, from.as_str()), (cache.join("pipelines"), "the cache's pipelines folder, the default"));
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
