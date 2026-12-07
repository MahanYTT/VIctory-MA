//! victory.exe exports `D3D12SDKVersion` and `D3D12SDKPath` (main.rs): Windows'
//! Direct3D 12 reads them from the process's executable to load Microsoft's
//! newer runtime from `D3D12\` beside it. An executable exports nothing by
//! itself, so the linker is told to.
//!
//! Direct3D 12 reads `D3D12SDKVersion` when `d3d12.dll` is loaded. Imported the
//! usual way, it is loaded before `main` runs, so the version `main` sets from
//! the `D3D12` folder (or Windows' own, without one) came too late and every
//! start asked for 614. Loaded on its first use instead, it reads that version.
//!
//! `/EXPORT:` and `/DELAYLOAD:` are MSVC's. A GNU linker takes the same two
//! names from a module definition file, and exporting them there also keeps
//! them from `--gc-sections`; without it the executable's export directory is
//! empty, Windows never sees a version, and every start asks its own Direct3D
//! 12 for shader model 6.6 — which Windows 10's stops at 6.5, so the game is
//! refused before a frame is drawn. `d3d12.dll` is imported the usual way
//! there: loaded before `main`, it reads the 614 the static starts with, which
//! is the version the `D3D12` folder holds.
fn main() {
    match std::env::var("CARGO_CFG_TARGET_ENV").as_deref() {
        Ok("msvc") => {
            println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKVersion,DATA");
            println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKPath,DATA");
            println!("cargo:rustc-link-arg-bins=/DELAYLOAD:d3d12.dll");
            println!("cargo:rustc-link-arg-bins=delayimp.lib");
        }
        _ => {
            let out = std::env::var("OUT_DIR").expect("cargo sets OUT_DIR");
            let def = std::path::Path::new(&out).join("victory-exports.def");
            std::fs::write(&def, "EXPORTS\nD3D12SDKVersion DATA\nD3D12SDKPath DATA\n")
                .expect("the .def is written into OUT_DIR");
            println!("cargo:rustc-link-arg-bins={}", def.display());
        }
    }

    // Match victory-gpu's VICTORY_BUILD so `victory --version` and the F3 panel
    // report the same CalVer release tag (e.g. `v2026.11.29-ma.1`) instead of
    // Cargo.toml's static `0.1.0`.
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=VICTORY_BUILD_NAME");
    let here = std::path::PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"),
    );
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(&here)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    for path in ["HEAD", "logs/HEAD", "packed-refs", "refs/tags"] {
        if let Some(p) = git(&["rev-parse", "--path-format=absolute", "--git-path", path]) {
            println!("cargo:rerun-if-changed={p}");
        }
    }
    let build = std::env::var("VICTORY_BUILD_NAME")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            match git(&["describe", "--tags", "--match", "v20*", "--long", "HEAD"]) {
                Some(d) => {
                    let mut parts = d.rsplitn(3, '-');
                    let (_, since, tag) = (
                        parts.next(),
                        parts.next().unwrap_or("0"),
                        parts.next().unwrap_or(&d),
                    );
                    if since == "0" {
                        tag.to_owned()
                    } else {
                        format!("{tag}-{since}")
                    }
                }
                None => git(&["rev-parse", "--short=8", "HEAD"])
                    .or_else(|| std::env::var("CARGO_PKG_VERSION").ok())
                    .unwrap_or_else(|| "unknown".to_owned()),
            }
        });
    println!("cargo:rustc-env=VICTORY_BUILD={build}");
    replacements(&here);
}

/// Replacement shader stage names and DXC target profiles.
const REPLACE_STAGES: [(&str, &str); 4] = [
    ("compute", "cs_6_6"),
    ("pixel", "ps_6_6"),
    ("vertex", "vs_6_6"),
    ("mesh", "ms_6_6"),
];

fn replace_profile(name: &str) -> Option<&'static str> {
    let (hash, stage) = name.split_once('.')?;
    if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    REPLACE_STAGES.iter().find(|(s, _)| *s == stage).map(|(_, p)| *p)
}

fn file_modified(path: &std::path::Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn newest_shader_include(dir: &std::path::Path, newest: &mut Option<std::time::SystemTime>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            newest_shader_include(&path, newest);
        } else if matches!(path.extension().and_then(|e| e.to_str()), Some("hlsli" | "h")) {
            *newest = (*newest).max(file_modified(&path));
        }
    }
}

fn find_dxc() -> std::path::PathBuf {
    if let Some(named) = std::env::var_os("DXC").filter(|d| !d.is_empty()) {
        return named.into();
    }
    #[cfg(windows)]
    {
        let kits = std::path::Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
        let mut found: Vec<std::path::PathBuf> = std::fs::read_dir(kits)
            .into_iter()
            .flatten()
            .flatten()
            .map(|version| version.path().join("x64").join("dxc.exe"))
            .filter(|exe| exe.is_file())
            .collect();
        found.sort();
        if let Some(newest) = found.pop() {
            return newest;
        }
    }
    "dxc".into()
}

fn compile_replacement(
    dxc: &std::path::Path,
    from: &std::path::Path,
    to: &std::path::Path,
    profile: &str,
    heap_size: Option<u32>,
) -> Result<(), String> {
    let part = to.with_extension("dxil.part");
    let mut command = std::process::Command::new(dxc);
    command.args(["-nologo", "-T", profile, "-E", "main", "-HV", "2021", "-O3", "-Qstrip_reflect"]);
    if let Some(size) = heap_size {
        command.arg(format!("-DVICTORY_VIEW_HEAP_SIZE={size}u"));
    }
    let run = command
        .arg(from)
        .arg("-Fo")
        .arg(&part)
        .output()
        .map_err(|e| format!("dxc ({}) did not start: {e}; set DXC to point to dxc.exe", dxc.display()))?;
    if !run.status.success() {
        return Err(format!("{}:\n{}", from.display(), String::from_utf8_lossy(&run.stderr)));
    }
    std::fs::rename(&part, to).map_err(|e| format!("{}: {e}", to.display()))
}

fn dxc_jobs() -> usize {
    if let Ok(val) = std::env::var("VICTORY_DXC_JOBS")
        && let Ok(n) = val.trim().parse::<usize>()
    {
        return n.clamp(1, 16);
    }
    std::thread::available_parallelism().map_or(2, |n| n.get().min(4))
}

/// Compiles optional `<16-hex>.<stage>.hlsl` replacement shaders from
/// `shaders/replace/` into `target/shader-replace/` (plus `heap-2097152/` when
/// `#include "view_heap_layout.hlsli"` is present) and copies `.views` /
/// `.interface` sidecars beside them. A no-op when `shaders/replace/` contains
/// no replacement sources, so CI runners without `dxc.exe` stay green.
fn replacements(manifest_dir: &std::path::Path) {
    let repo = manifest_dir.join("..").join("..");
    let shaders = repo.join("shaders");
    let sources = shaders.join("replace");
    let out = repo.join("target").join("shader-replace");
    println!("cargo:rerun-if-changed={}", shaders.display());
    println!("cargo:rerun-if-changed={}", out.display());
    println!("cargo:rerun-if-env-changed=DXC");
    println!("cargo:rerun-if-env-changed=VICTORY_DXC_JOBS");
    let Ok(entries) = std::fs::read_dir(&sources) else {
        return;
    };
    let mut files: Vec<std::path::PathBuf> = entries.flatten().map(|e| e.path()).collect();
    files.sort();
    let has_inputs = files.iter().any(|p| {
        matches!(
            p.extension().and_then(|e| e.to_str()),
            Some("hlsl" | "views" | "interface")
        )
    });
    if !has_inputs {
        return;
    }
    std::fs::create_dir_all(&out).unwrap_or_else(|e| panic!("{}: {e}", out.display()));
    let mut include = None;
    newest_shader_include(&shaders, &mut include);
    let mut failed: Vec<String> = Vec::new();
    let mut jobs: Vec<(&std::path::Path, std::path::PathBuf, &'static str, Option<u32>)> = Vec::new();
    for path in &files {
        let (Some(name), Some(kind)) = (
            path.file_stem().and_then(|s| s.to_str()),
            path.extension().and_then(|e| e.to_str()),
        ) else {
            continue;
        };
        if !matches!(kind, "hlsl" | "views" | "interface") {
            continue;
        }
        let Some(profile) = replace_profile(name) else {
            failed.push(format!(
                "{}: not named <16 hex digits>.<compute|pixel|vertex|mesh>.{kind}",
                path.display()
            ));
            continue;
        };
        let from = file_modified(path);
        if kind != "hlsl" {
            let to = out.join(format!("{name}.{kind}"));
            if file_modified(&to) < from
                && let Err(e) = std::fs::copy(path, &to)
            {
                failed.push(format!("{}: {e}", to.display()));
            }
            continue;
        }
        let source = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let uses_layout = source
            .lines()
            .any(|line| line.trim() == "#include \"view_heap_layout.hlsli\"");
        for (dir, wide) in [(out.clone(), false), (out.join("heap-2097152"), true)] {
            if wide && !uses_layout {
                continue;
            }
            std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
            let to = dir.join(format!("{name}.dxil"));
            if file_modified(&to).is_some_and(|made| Some(made) >= from && Some(made) >= include) {
                continue;
            }
            jobs.push((
                path.as_path(),
                to,
                profile,
                uses_layout.then_some(if wide { 2_097_152 } else { 1_000_000 }),
            ));
        }
    }
    if !jobs.is_empty() {
        let compiler = find_dxc();
        const HEAVY_SHADER_BYTES: u64 = 150 * 1024;
        let (serial_jobs, parallel_jobs_list): (Vec<_>, Vec<_>) = jobs
            .into_iter()
            .partition(|(from, _, _, _)| std::fs::metadata(from).is_ok_and(|m| m.len() > HEAVY_SHADER_BYTES));
        for (from, to, profile, heap_size) in serial_jobs {
            if let Err(e) = compile_replacement(&compiler, from, &to, profile, heap_size) {
                failed.push(e);
            }
        }
        if !parallel_jobs_list.is_empty() {
            let workers = dxc_jobs().min(parallel_jobs_list.len());
            let next = std::sync::atomic::AtomicUsize::new(0);
            let compile_failed = std::sync::Mutex::new(Vec::new());
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| {
                        loop {
                            let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(&(from, ref to, profile, heap_size)) = parallel_jobs_list.get(index) else {
                                break;
                            };
                            if let Err(e) = compile_replacement(&compiler, from, to, profile, heap_size) {
                                compile_failed.lock().unwrap().push((index, e));
                            }
                        }
                    });
                }
            });
            let mut compile_failed = compile_failed.into_inner().unwrap();
            compile_failed.sort_by_key(|(index, _)| *index);
            failed.extend(compile_failed.into_iter().map(|(_, e)| e));
        }
    }
    assert!(failed.is_empty(), "replacement shaders:\n{}", failed.join("\n"));
}