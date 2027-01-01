//! `victory`: VIctory-MA launcher and command-line front end.
//!
//! Running with no arguments opens the VIctory-MA Deck launcher; passing a
//! subcommand runs the CLI or title runtime directly. Every command reads the
//! user's own files and writes only to stdout or to the user's cache directory
//! (outside the repository).

#![cfg_attr(
    all(windows, not(debug_assertions), feature = "launcher"),
    windows_subsystem = "windows"
)]

mod agility;
mod census;
mod constant_heap;
mod copyback;
mod discord_rpc;
mod drawn_beside;
mod first_person_fov;
mod first_person_suite;
mod heap_events;
mod hooks;
mod inspect;
mod list_room;
mod mips;
mod mods;
mod native_bundle;
mod occlusion_recomp;
mod patch_util;
mod pieces;
mod rain;
mod record_room;
mod run;
mod scene_pool;
mod script_rate;
mod sdks;
mod shader;
mod spin_fixes;
mod stability;
mod subrender;
mod title_fast;
mod title_limits;
mod title_opt;
mod translate;
mod tupdate;
mod vise;
mod visual_fixes;
mod water_pace;
mod weather;
mod wheel_contacts;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

/// The process's allocator: mimalloc v3 (3.3.2), whose per-thread heaps
/// keep the translation workers and the recording threads from queueing on
/// the system heap's locks. Only Rust's global allocator goes through
/// mimalloc; the title's CRT `malloc`, `XMemVirtualAlloc`, D3D12 and the
/// driver keep the system's heaps and `VirtualAlloc`.
#[cfg(not(feature = "diagnostics"))]
#[global_allocator]
static HEAP: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(feature = "diagnostics")]
#[global_allocator]
static HEAP: victory_gpu::Counting<mimalloc::MiMalloc> = victory_gpu::Counting(mimalloc::MiMalloc);

/// mimalloc commit tuning: only tighten purge delay and on-demand page commit
/// on `<= 16 GiB` RAM hosts where commit headroom is scarce. On `> 16 GiB`
/// hosts, mimalloc v3's default 1000 ms purge delay and eager segment commit
/// avoid periodic `VirtualFree(MEM_DECOMMIT)` / `VirtualAlloc(MEM_COMMIT)`
/// kernel MM stalls across worker threads.
/// Enum ids of `mi_option_e` in mimalloc v3 (`mimalloc` 0.1.52 /
/// `libmimalloc-sys` 0.1.49): `mi_option_purge_delay` = 15,
/// `mi_option_page_commit_on_demand` = 40.
#[cfg(windows)]
const MI_OPTION_PURGE_DELAY: i32 = 15;
#[cfg(windows)]
const MI_OPTION_PAGE_COMMIT_ON_DEMAND: i32 = 40;
#[cfg(any(windows, test))]
const LOW_RAM_MOST_GIB: u64 = 16;

#[cfg(windows)]
unsafe extern "C" {
    // Exported by the mimalloc library the `mimalloc` crate links (without
    // its `extended` feature the binding is not re-exported).
    fn mi_option_set_default(option: i32, value: std::ffi::c_long);
}

#[cfg(any(windows, test))]
fn wants_low_ram_allocator_tuning(ram_gib: Option<u64>) -> bool {
    ram_gib.is_some_and(|gib| (1..=LOW_RAM_MOST_GIB).contains(&gib))
}

#[cfg(windows)]
fn total_ram_gib() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `status` is properly initialized with its byte size for Win32 `GlobalMemoryStatusEx`.
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status.ullTotalPhys >> 30)
}

/// Applies low-RAM mimalloc defaults only on `<= 16 GiB` hosts. Defaults only:
/// an explicit `MIMALLOC_PURGE_DELAY` / `MIMALLOC_PAGE_COMMIT_ON_DEMAND`
/// environment variable still wins.
#[cfg(windows)]
fn tune_allocator() {
    if !wants_low_ram_allocator_tuning(total_ram_gib()) {
        return;
    }
    // SAFETY: writes mimalloc's option table for valid v3 option ids only.
    unsafe {
        mi_option_set_default(MI_OPTION_PURGE_DELAY, 10);
        mi_option_set_default(MI_OPTION_PAGE_COMMIT_ON_DEMAND, 1);
    }
}

/// The build's identity (`build.rs` `build_id`), kept in the executable as
/// `VICTORY-BUILD-ID:<id>;` for the release script to check and logged at start.
#[used]
static BUILD_ID: &str = concat!("VICTORY-BUILD-ID:", env!("VICTORY_BUILD_ID"), ";");

#[derive(Parser)]
#[command(
    name = "victory",
    version = env!("VICTORY_BUILD"),
    about = "VIctory-MA — Run an Xbox Series title natively on Windows"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Replay a private descriptor table trace on the CPU with the title closed.
    #[cfg(feature = "replay")]
    ReplayTables {
        /// Complete .vkt captured with VICTORY_TABLE_REPLAY_CAPTURE.
        capture: PathBuf,
        /// New directory for the verification report and timing samples.
        #[arg(long)]
        out: PathBuf,
        /// Even number of four-slot control blocks, from 2 through 64.
        #[arg(long, default_value_t = 12)]
        iterations: u32,
        /// Number of worker threads across independent recorded lanes.
        #[arg(long, default_value_t = 1)]
        workers: usize,
    },
    /// Replay one private HDR sharpening capture without starting the title.
    #[cfg(feature = "replay")]
    Replay {
        /// A complete .vkr captured with VICTORY_REPLAY_CAPTURE.
        capture: PathBuf,
        /// New directory for raw samples, metadata and HLSL.
        #[arg(long)]
        out: PathBuf,
        /// Trusted local compute DXIL. Defaults to the tiled version of the same shader.
        #[arg(long)]
        candidate: Option<PathBuf>,
        /// Even number of ABBA/BAAB blocks in each of A/A and A/B.
        #[arg(long, default_value_t = 24)]
        blocks: u32,
    },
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
        /// Worker threads (default: every logical core; with --pipelines
        /// 3/4 of them, 2 to 24, fewer on low commit headroom).
        #[arg(long)]
        jobs: Option<usize>,
    },
    /// Pre-warm the gameplay disk shader cache (`VICTORY_CACHE_DIR/shaders`)
    /// using the exact same host device limits and cache key as `victory run`.
    PrepareShaders {
        paths: Vec<PathBuf>,
        /// Also warm host D3D12 pipelines for each translated shader (alias for full).
        #[arg(long, conflicts_with = "prepare_mode")]
        pipelines: bool,
        /// Choose offline preparation. Without either flag, only translate shaders.
        #[arg(long, value_enum)]
        prepare_mode: Option<translate::PrepareMode>,
        /// Worker threads. Pipeline checks default to 3/4 of logical CPUs,
        /// capped at 24 (8 on AMD). Low memory can reduce concurrency.
        #[arg(long)]
        jobs: Option<usize>,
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
        /// Override the saved console model (defaults to Series X if not saved).
        #[arg(long, value_enum)]
        console: Option<Console>,
        /// Target in MB for lowering texture and geometry category budgets,
        /// relative to the console's streaming pool. The native total pool
        /// stays available for required loads. The title drops levels to fit
        /// the category targets.
        #[arg(long, value_name = "MB")]
        stream_budget: Option<u64>,
        /// The budget of the card's memory the layer goes by, in MB, in
        /// place of the system's where it is lower: for a card other
        /// programs share, or to run as a smaller card.
        #[arg(long, value_name = "MB")]
        card_budget: Option<u64>,
        /// Arguments for the title, after `--` (it reads the whole command
        /// line; a title that relaunches itself passes some).
        #[arg(last = true)]
        title_args: Vec<String>,
    },
    /// Show the paths the environment gives (`VICTORY_GAME_DIR`,
    /// `VICTORY_CACHE_DIR`, `VICTORY_DATA_DIR`) and check them.
    Config,
    /// Put NVIDIA's shader heap setting into this program's driver profile
    /// (`victory-gpu` `nvprofile.rs`). Exit code 0 set, 1 failed, 2 needs
    /// administrator rights, 3 nothing to do here.
    #[command(visible_alias = "nv-profile")]
    Nvprofile {
        /// Set the shader heap to 512 (default), 1024, or 2048 MiB (requires Administrator).
        #[arg(long, value_name = "MB")]
        mb: Option<u32>,
        /// Accepted for launcher compatibility.
        #[arg(long)]
        isolate_dxcache: bool,
        /// Accepted for launcher compatibility.
        #[arg(long, value_name = "DIR")]
        dxcache_dir: Option<PathBuf>,
        /// Accepted for launcher compatibility.
        #[arg(long, value_name = "MB|unlimited")]
        dxcache_mb: Option<String>,
        /// Accepted for launcher compatibility.
        #[arg(long)]
        allow_existing_profile: bool,
        /// Remove the shader heap profile (requires Administrator).
        #[arg(long)]
        remove: bool,
        /// Show current NVIDIA shader heap status without writing.
        #[arg(long)]
        status: bool,
        /// Extra executables to check or register by name or path.
        #[arg(long = "exe", value_name = "EXE")]
        exes: Vec<String>,
    },
    /// Launch the title with automatic game discovery and runtime setup.
    Play {
        /// Optional path to `game_scarlett_master.exe` or the game directory.
        exe: Option<PathBuf>,
        /// Override the saved console model (defaults to Series X if not saved).
        #[arg(long, value_enum)]
        console: Option<Console>,
        /// Shorthand for `--console series-s`.
        #[arg(long)]
        series_s: bool,
        /// Target in MB for lowering texture and geometry category budgets.
        #[arg(long, value_name = "MB")]
        stream_budget: Option<u64>,
        /// Override VRAM budget in MB.
        #[arg(long, value_name = "MB")]
        card_budget: Option<u64>,
        /// Output resolution override (`1440`, `4k`, `1080to1440`, `2560x1440`, `3840x2160`, `3440x1440`, `5120x1440`, `720`).
        #[arg(long, value_name = "RES")]
        res: Option<String>,
        /// Upscaler quality mode (`quality`, `balanced`, `performance`, `ultraperformance`, `ultraquality`, `dlaa`, `native`, `off`).
        #[arg(long, value_name = "MODE")]
        dlss: Option<String>,
        /// Explicit upscaler backend (`auto`, `dlss`, `fsr`, `xess`, `dittosr`, `off`).
        #[arg(long, value_name = "BACKEND")]
        upscaler: Option<String>,
        /// Frame generation backend (`auto`, `dlss`, `fsr`, `fsr4`, `xess`, `mvfg`, `ditto`).
        #[arg(long, value_name = "TYPE")]
        fg_type: Option<String>,
        /// Frame generation multiplier (`0`..=`6`, `off`, `2x`..=`6x`).
        #[arg(long, value_name = "MULT")]
        framegen: Option<String>,
        /// Target frame rate cap (`20`..=`240`, or `0` / `1000` for unlimited).
        #[arg(long, value_name = "FPS")]
        fps: Option<u32>,
        /// Native 1:1 mouse aim flag (enabled by default; accepted for launcher compatibility).
        #[arg(long)]
        native_mouse: bool,
        /// Skip automatic runtime downloads.
        #[arg(long)]
        no_auto_fetch: bool,
        /// Disable VISE script extender for this launch (equivalent to `VICTORY_VISE=0`).
        #[arg(long)]
        no_vise: bool,
        /// Arguments for the title, after `--`.
        #[arg(last = true)]
        title_args: Vec<String>,
    },
    /// Translate shaders and pre-warm the gameplay shader cache (launcher compatibility alias for `prepare-shaders`).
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
    /// Download NVIDIA DLSS / DLSS-G / Streamline runtimes into `%LOCALAPPDATA%\victory\nvidia-sdk`.
    GetDlss,
    /// Download AMD FidelityFX FSR 3/4 runtimes into `%LOCALAPPDATA%\victory\amd-fidelityfx`.
    GetFsr,
    /// Download Microsoft D3D12 Agility SDK 1.620.2 beside `victory.exe`.
    GetD3d12,
    /// Download MFG Unlocker into `%LOCALAPPDATA%\victory\mfg-unlocker`.
    GetMfg,
    /// Download and verify VISE v1.2.6 into `%LOCALAPPDATA%\victory\vise`.
    GetVise,
    /// Manage the integrated VISE v1.2.6 script extender (status, plugins, Luau scripts, enable/disable).
    Vise {
        #[command(subcommand)]
        action: vise::ViseAction,
    },
    /// Delete cached translated shaders and compiled D3D12 pipeline blobs.
    ClearShaders,
    /// Delegate to the experimental native PC renderer launcher (`victory-native.exe`).
    Native {
        /// Arguments forwarded directly to `victory-native.exe` (`plan|prepare|play <game_dir> ...`).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Unimplemented {
    Trap,
    Zero,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Console {
    SeriesX,
    SeriesS,
    Ps5Pro,
}

fn play_console(console: Option<Console>, series_s: bool) -> Option<Console> {
    console.or_else(|| series_s.then_some(Console::SeriesS))
}

#[cfg(all(windows, not(debug_assertions), feature = "launcher"))]
fn attach_parent_console_if_needed() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
        fn GetStdHandle(std_handle: u32) -> isize;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
    // SAFETY: read-only std-handle checks; AttachConsole only runs when the
    // GUI-subsystem process has neither a redirected stdout nor stderr handle.
    unsafe {
        let out = GetStdHandle(STD_OUTPUT_HANDLE);
        let err = GetStdHandle(STD_ERROR_HANDLE);
        if (out == 0 || out == -1) && (err == 0 || err == -1) {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

fn main() -> Result<()> {
    let has_cli_args = std::env::args_os().len() > 1;
    #[cfg(all(windows, not(debug_assertions), feature = "launcher"))]
    if has_cli_args {
        attach_parent_console_if_needed();
    }
    #[cfg(windows)]
    tune_allocator();
    agility::choose();
    #[cfg(feature = "launcher")]
    if !has_cli_args {
        victory_deck::run_with_host(victory_deck::LaunchHost {
            embedded_build: Some(env!("VICTORY_BUILD").to_owned()),
            nv_heap_mb: None,
            query_nv_heap: Some(victory_gpu::nvprofile::current_heap_mb),
            native_embedded: native_bundle::is_embedded(),
        })
        .map_err(|e| anyhow::anyhow!("launcher failed: {e}"))?;
        return Ok(());
    }
    victory_core::logging::init();
    // The baseline launcher inspects this marker before starting a v3 binary
    // on older CPUs. Leave custom builds targeting a lower baseline alone.
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx2",
        target_feature = "bmi1",
        target_feature = "bmi2",
        target_feature = "f16c",
        target_feature = "fma",
        target_feature = "lzcnt",
        target_feature = "movbe",
        target_feature = "popcnt",
        target_feature = "sse4.2",
        target_feature = "cmpxchg16b",
    ))]
    std::hint::black_box("VIctory-MA-CPU:x86-64-v3;");
    // Logs the whole marker so link-time optimisation cannot drop its text.
    tracing::info!(build = std::hint::black_box(BUILD_ID), "victory build");
    victory_tracy::thread_name("victory-main");
    victory_tracy::wait_for_profiler();
    let cli = Cli::parse();
    let command = match cli.command {
        Some(cmd) => cmd,
        None => Command::Play {
            exe: None,
            console: None,
            series_s: false,
            stream_budget: None,
            card_budget: None,
            res: None,
            dlss: None,
            upscaler: None,
            fg_type: None,
            framegen: None,
            fps: None,
            native_mouse: false,
            no_auto_fetch: false,
            no_vise: false,
            title_args: Vec::new(),
        },
    };
    let result = match command {
        #[cfg(feature = "replay")]
        Command::ReplayTables { capture, out, iterations, workers } => {
            victory_gpu::tablefill::replay::run(&capture, &out, iterations, workers)
                .map_err(anyhow::Error::msg)
        }
        #[cfg(feature = "replay")]
        Command::Replay { capture, out, candidate, blocks } => {
            victory_gpu::sharpen::replay::run(&capture, &out, candidate.as_deref(), blocks)
                .map_err(anyhow::Error::msg)
        }
        Command::Inspect {
            file,
            imports,
            exports,
        } => inspect::run(&file, imports, exports),
        Command::Census {
            paths,
            strict,
            missing,
        } => census::run(paths, strict, missing),
        Command::LibExports { lib, list } => inspect::lib_exports(&lib, list),
        Command::ShaderInfo {
            paths,
            verbose,
            disasm,
        } => shader::run(paths, verbose || disasm, disasm),
        Command::Translate {
            paths,
            validate,
            pipelines,
            list,
            jobs,
        } => {
            // `VICTORY_VIEW_LIMIT=<null slot>`: translate as on a host whose view heap is capped
            // there, with the end of the title's slots that follows from it.
            if let Some(n) = std::env::var("VICTORY_VIEW_LIMIT").ok().and_then(|v| v.parse().ok()) {
                victory_hle::translate_as_host(n);
            }
            if pipelines {
                victory_loader::report_unhandled_crashes();
            }
            translate::run(paths, validate, pipelines, list, jobs)
        }
        Command::PrepareShaders {
            paths,
            pipelines,
            prepare_mode,
            jobs,
        } => {
            use translate::PrepareMode;
            // Include the faulting module in the launcher's current-run diagnostics.
            victory_loader::report_unhandled_crashes();
            let mode = prepare_mode.unwrap_or(if pipelines { PrepareMode::Full } else { PrepareMode::Fast });
            translate::prepare_shaders(paths, mode, jobs)
        }
        Command::Run {
            exe,
            unimplemented,
            strict,
            execute,
            console,
            stream_budget,
            card_budget,
            title_args,
        } => {
            // Mods load before the title is mapped and started, as upstream's do.
            if execute {
                victory_core::logging::start_play_log(BUILD_ID);
                mods::start_ultrawide(exe.parent());
                mods::load_mods();
            }
            run::run(&exe, unimplemented, strict, execute, console, stream_budget, card_budget, &title_args)
        }
        Command::Config => show_config(),
        Command::Nvprofile {
            mb,
            isolate_dxcache: _,
            dxcache_dir: _,
            dxcache_mb: _,
            allow_existing_profile: _,
            remove,
            status,
            exes,
        } => std::process::exit(victory_hle::nvprofile::command_with_options(
            status, mb, remove, &exes,
        )),
        Command::Play {
            exe,
            console,
            series_s,
            stream_budget,
            card_budget,
            res,
            dlss,
            upscaler,
            fg_type,
            framegen,
            fps,
            native_mouse,
            no_auto_fetch,
            no_vise,
            title_args,
        } => (|| -> Result<()> {
            victory_core::logging::start_play_log(BUILD_ID);
            sdks::apply_play_flags(&sdks::PlayFlags {
                res,
                dlss,
                upscaler,
                fg_type,
                framegen,
                fps,
                native_mouse,
                no_auto_fetch,
                no_vise,
            });
            let resolved_console = play_console(console, series_s);
            let exe = sdks::find_game_exe(exe)?;
            sdks::ensure_for_play(&exe);
            mods::start_ultrawide(exe.parent());
            mods::load_mods();
            run::run(
                &exe,
                Unimplemented::Trap,
                false,
                true,
                resolved_console,
                stream_budget,
                card_budget,
                &title_args,
            )
        })(),
        Command::Preload {
            paths,
            jobs,
            used: _,
            all,
        } => {
            use translate::PrepareMode;
            victory_loader::report_unhandled_crashes();
            let mode = if all { PrepareMode::Full } else { PrepareMode::Fast };
            translate::prepare_shaders(paths, mode, jobs)
        }
        Command::GetDlss => sdks::get_dlss(),
        Command::GetFsr => sdks::get_fsr(),
        Command::GetD3d12 => sdks::get_d3d12(),
        Command::GetMfg => sdks::get_mfg(),
        Command::GetVise => sdks::get_vise(),
        Command::Vise { action } => vise::run_command(action),
        Command::ClearShaders => sdks::clear_shaders(),
        Command::Native { args } => run_native_command(&args),
    };
    if let Err(ref e) = result {
        tracing::error!(error = %e, "victory exited with error");
        victory_core::logging::shutdown();
    }
    result
}

fn run_native_command(args: &[String]) -> Result<()> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf));

    // Resolution order:
    // 1. Explicit `VICTORY_NATIVE_BIN` override (developer testing)
    // 2. Manual drop-in beside `victory.exe` (or `<exe_dir>\native\`)
    // 3. Self-extracted bundle embedded inside `victory.exe` (zero-setup release default)
    // 4. Previously extracted `%LOCALAPPDATA%\victory\native\bin` or local workspace `native\target\release`
    let mut native_exe = std::env::var_os("VICTORY_NATIVE_BIN")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_file());

    if native_exe.is_none()
        && let Some(ref dir) = exe_dir
    {
        for cand in [dir.join("victory-native.exe"), dir.join("native").join("victory-native.exe")] {
            if cand.is_file() {
                native_exe = Some(cand);
                break;
            }
        }
    }

    if native_exe.is_none() {
        native_exe = native_bundle::ensure_extracted()?;
    }

    if native_exe.is_none() {
        let mut fallback = Vec::new();
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            fallback.push(
                PathBuf::from(local)
                    .join("victory")
                    .join("native")
                    .join("bin")
                    .join("victory-native.exe"),
            );
        }
        if let Ok(cwd) = std::env::current_dir() {
            fallback.push(cwd.join("native").join("target").join("release").join("victory-native.exe"));
        }
        native_exe = fallback.into_iter().find(|p| p.is_file());
    }

    let Some(native_exe) = native_exe else {
        anyhow::bail!(
            "Native PC renderer tools are not bundled in this build and were not found beside victory.exe. \
             Use a release build of victory.exe (which bundles them automatically) or build `native/` with \
             `cargo build --release --manifest-path native/Cargo.toml`."
        );
    };

    let mut cmd = std::process::Command::new(&native_exe);
    cmd.args(args);
    #[cfg(windows)]
    {
        // When launched from the GUI launcher (no parent console and no redirected
        // stdout), open a dedicated console window so `victory-native.exe` and
        // `victory-shadermaker.exe` display live preparation progress instead of
        // writing into a null handle.
        if !has_stdout_handle() {
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
            cmd.creation_flags(CREATE_NEW_CONSOLE);
        }
    }
    if std::env::var_os("VICTORY_NATIVE_SDK_DIR").is_none_or(|v| v.is_empty())
        && let Some(ref dir) = exe_dir
    {
        cmd.env("VICTORY_NATIVE_SDK_DIR", dir);
    }
    if std::env::var_os("VICTORY_NATIVE_AUTO_FETCH").is_none_or(|v| v.is_empty()) {
        cmd.env("VICTORY_NATIVE_AUTO_FETCH", "1");
    }

    let status = cmd
        .status()
        .map_err(|e| anyhow::anyhow!("failed to start {}: {e}", native_exe.display()))?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

#[cfg(windows)]
fn has_stdout_handle() -> bool {
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> isize;
    }
    // SAFETY: Win32 GetStdHandle with standard handle constant has no preconditions.
    let h = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    h != 0 && h != -1
}

fn show_config() -> Result<()> {
    let cfg = victory_core::Config::load()?;
    let game = match &cfg.game_dir {
        Some(p) if p.exists() => format!("{}", p.display()),
        Some(p) => format!("{}  (does not exist)", p.display()),
        None => "(not set)".to_owned(),
    };
    println!("game_dir    : {game}");
    println!("cache_dir   : {}", cfg.cache_dir.display());
    println!("data_dir    : {}", cfg.data_dir.display());
    for p in cfg.game_dir.iter().chain([&cfg.cache_dir, &cfg.data_dir]) {
        if let Err(e) = victory_core::ensure_outside_repo(p) {
            println!("POLICY VIOLATION: {e}");
        }
    }
    Ok(())
}

/// Paths given on the command line, or the game directory (`VICTORY_GAME_DIR`).
pub(crate) fn default_paths(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    if !paths.is_empty() {
        return Ok(paths);
    }
    let game = victory_core::Config::load()?.game_dir;
    anyhow::ensure!(game.is_some(), "no paths given and VICTORY_GAME_DIR is not set");
    Ok(game.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    #[test]
    fn console_cli_preserves_saved_choice_unless_explicit() {
        let run = Cli::try_parse_from(["victory", "run", "fixture.exe"]).unwrap();
        assert!(matches!(run.command, Some(Command::Run { console: None, .. })));
        let run = Cli::try_parse_from(["victory", "run", "fixture.exe", "--console", "series-s"]).unwrap();
        assert!(matches!(run.command, Some(Command::Run { console: Some(Console::SeriesS), .. })));
        assert_eq!(play_console(None, false), None);
        assert_eq!(play_console(None, true), Some(Console::SeriesS));
        assert_eq!(play_console(Some(Console::SeriesX), true), Some(Console::SeriesX));
    }

    #[test]
    fn nvprofile_answers_to_nv_profile_too() {
        for name in ["nvprofile", "nv-profile"] {
            let cli = Cli::try_parse_from(["victory", name]).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(matches!(cli.command, Some(Command::Nvprofile { .. })), "{name}");
            let status = Cli::try_parse_from(["victory", name, "--status"]).unwrap();
            assert!(matches!(status.command, Some(Command::Nvprofile { status: true, .. })));
            let mb = Cli::try_parse_from(["victory", name, "--mb", "2048"]).unwrap();
            assert!(matches!(mb.command, Some(Command::Nvprofile { mb: Some(2048), .. })));
            let help = Cli::try_parse_from(["victory", name, "--help"]).err().expect("subcommand help");
            assert_eq!(help.kind(), ErrorKind::DisplayHelp, "{name}");
        }
        assert!(Cli::try_parse_from(["victory", "nv_profile"]).is_err());
    }

    #[test]
    fn play_accepts_all_ma_launcher_arguments() {
        let cli = Cli::try_parse_from([
            "dxhost64.exe",
            "play",
            r"D:\Games\GTA6\game_scarlett_master.exe",
            "--res",
            "1440",
            "--dlss",
            "quality",
            "--fg-type",
            "dlss",
            "--fps",
            "1000",
            "--framegen",
            "3",
            "--upscaler",
            "dlss",
            "--stream-budget",
            "4000",
            "--card-budget",
            "12288",
            "--native-mouse",
        ])
        .expect("launcher play CLI must parse cleanly");
        assert!(matches!(cli.command, Some(Command::Play { .. })));
        assert_eq!(sdks::map_resolution("1440").as_deref(), Some("2560x1440"));
        assert_eq!(sdks::map_resolution("4k").as_deref(), Some("3840x2160"));
        assert_eq!(sdks::map_upscaler_mode("dlaa"), Some("native"));
        assert_eq!(sdks::map_framegen_mult("3"), Some("3x"));
        assert_eq!(sdks::map_framegen_mult("0"), Some("off"));
    }

    #[test]
    fn nvprofile_alias_is_visible_in_help() {
        let help = Cli::try_parse_from(["victory", "--help"]).err().expect("top-level help");
        assert_eq!(help.kind(), ErrorKind::DisplayHelp);
        let text = help.to_string();
        assert!(text.split_whitespace().any(|word| word == "nvprofile"), "{text}");
        assert!(text.contains("nv-profile"), "{text}");
    }

    #[test]
    fn vise_cli_commands_parse() {
        let get = Cli::try_parse_from(["victory", "get-vise"]).unwrap();
        assert!(matches!(get.command, Some(Command::GetVise)));
        let st = Cli::try_parse_from(["victory", "vise", "status"]).unwrap();
        assert!(matches!(st.command, Some(Command::Vise { action: vise::ViseAction::Status })));
        let tog = Cli::try_parse_from(["victory", "vise", "toggle-plugin", "vise-console"]).unwrap();
        assert!(matches!(tog.command, Some(Command::Vise { action: vise::ViseAction::TogglePlugin { .. } })));
        let play = Cli::try_parse_from(["victory", "play", "--no-vise"]).unwrap();
        assert!(matches!(play.command, Some(Command::Play { no_vise: true, .. })));
    }

    #[test]
    fn native_cli_subcommand_forwards_flags() {
        let cli = Cli::try_parse_from([
            "victory",
            "native",
            "play",
            r"D:\Games\Title",
            "--hosted",
            "--nvidia",
            "--resolution",
            "2560x1440",
        ])
        .expect("native CLI must forward flags without rejecting hyphens");
        match cli.command {
            Some(Command::Native { args }) => {
                assert_eq!(args, ["play", r"D:\Games\Title", "--hosted", "--nvidia", "--resolution", "2560x1440"]);
            }
            _ => panic!("expected Command::Native"),
        }
    }
}
