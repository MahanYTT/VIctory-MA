//! Compiles D3D12 Memory Allocator (`d3d12ma/`), compiles replacement shaders
//! when missing or outdated (`shaders/replace/` -> `target/shader-replace/`),
//! and embeds all compiled replacement containers and sidecars directly into
//! `victory-gpu` so standalone `victory.exe` works without external folders.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

#[path = "../../apps/victory/build_support/dxc_path.rs"]
mod dxc_path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=d3d12ma");
    println!("cargo:rerun-if-changed=d3d12ma/D3D12MemAlloc.cpp");
    println!("cargo:rerun-if-changed=d3d12ma/D3D12MemAlloc.h");
    println!("cargo:rerun-if-changed=d3d12ma/impl.cpp");
    println!("cargo:rerun-if-changed=d3d12ma/shim.cpp");
    println!("cargo:rerun-if-env-changed=VICTORY_BUILD_NAME");
    println!("cargo:rerun-if-env-changed=VICTORY_BUILD");
    let build = std::env::var("VICTORY_BUILD_NAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("VICTORY_BUILD").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| "v2026.12.14-ma.1".to_owned());
    println!("cargo:rustc-env=VICTORY_BUILD={build}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        cc::Build::new()
            .cpp(true)
            .std("c++17")
            .define("_DISABLE_CONSTEXPR_MUTEX_CONSTRUCTOR", "1")
            .include("d3d12ma")
            .file("d3d12ma/impl.cpp")
            .file("d3d12ma/shim.cpp")
            .warnings(false)
            .compile("victory_d3d12ma");
    }

    let out = replacements();
    emit_embedded_shader_replace(&out);
}

/// A replacement's stage names and dxc's target profiles.
const STAGES: [(&str, &str); 4] = [("compute", "cs_6_6"), ("pixel", "ps_6_6"), ("vertex", "vs_6_6"), ("mesh", "ms_6_6")];

/// The target profile of a file named `<16 hex>.<stage>` (without its
/// extension); `None` for any other name.
fn profile(name: &str) -> Option<&'static str> {
    let (hash, stage) = name.split_once('.')?;
    if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    STAGES.iter().find(|(s, _)| *s == stage).map(|(_, p)| *p)
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The newest include under `dir`, by modification time.
fn newest_include(dir: &Path, newest: &mut Option<SystemTime>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            newest_include(&path, newest);
        } else if matches!(path.extension().and_then(|e| e.to_str()), Some("hlsli" | "h")) {
            *newest = (*newest).max(modified(&path));
        }
    }
}

fn dxc() -> PathBuf {
    let named = std::env::var_os("DXC").filter(|d| !d.is_empty());
    if let Some(named) = &named
        && !dxc_path::is_bare(named)
    {
        return named.into();
    }
    if cfg!(windows) && named.is_none() {
        let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
        let mut found: Vec<PathBuf> = std::fs::read_dir(kits)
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
    println!("cargo:rerun-if-env-changed=PATH");
    println!("cargo:rerun-if-env-changed=PATHEXT");
    let name = named.unwrap_or_else(|| "dxc".into());
    let path = std::env::var_os("PATH").unwrap_or_default();
    let pathext = cfg!(windows).then(|| std::env::var("PATHEXT").unwrap_or_default());
    dxc_path::on_path(&name, &path, pathext.as_deref(), Path::is_file).unwrap_or_else(|| name.into())
}

/// One file compiled; written beside the output and renamed, so a reader
/// never sees half a file, and on failure the old output stays.
fn compile(
    dxc: &Path,
    from: &Path,
    to: &Path,
    profile: &str,
    heap_size: Option<u32>,
    rt_counts: bool,
) -> Result<(), String> {
    let part = to.with_extension("dxil.part");
    let mut command = Command::new(dxc);
    command.args([
        "-nologo",
        "-T",
        profile,
        "-E",
        "main",
        "-HV",
        "2021",
        "-enable-16bit-types",
        "-O3",
        "-Qstrip_reflect",
        "-Qstrip_debug",
    ]);
    if let Some(size) = heap_size {
        // No -validator-version pin: dxc 1.8 (the current Windows SDK) rejects
        // 1.9, and the DXIL it emits is what every existing replacement uses.
        command.arg(format!("-DVICTORY_VIEW_HEAP_SIZE={size}u"));
    }
    if rt_counts {
        command.arg("-DVICTORY_RT_COUNTS=1");
    }
    let run = command
        .arg(from)
        .arg("-Fo")
        .arg(&part)
        .output()
        .map_err(|e| format!("dxc ({}) did not start: {e}; name the compiler in DXC", dxc.display()))?;
    if !run.status.success() {
        return Err(format!("{}:\n{}", from.display(), String::from_utf8_lossy(&run.stderr)));
    }
    std::fs::rename(&part, to).map_err(|e| format!("{}: {e}", to.display()))
}

fn parallel_jobs() -> usize {
    if let Ok(val) = std::env::var("VICTORY_DXC_JOBS")
        && let Ok(n) = val.trim().parse::<usize>()
    {
        return n.clamp(1, 16);
    }
    std::thread::available_parallelism().map_or(2, |n| n.get().min(4))
}

fn replacements() -> PathBuf {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    let shaders = repo.join("shaders");
    let sources = shaders.join("replace");
    let out = repo.join("target").join("shader-replace");
    println!("cargo:rerun-if-changed={}", shaders.display());
    println!("cargo:rerun-if-changed={}", out.display());
    let wide_sub = out.join("heap-2097152");
    if wide_sub.exists() {
        println!("cargo:rerun-if-changed={}", wide_sub.display());
    }
    println!("cargo:rerun-if-env-changed=DXC");
    println!("cargo:rerun-if-env-changed=VICTORY_DXC_JOBS");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_DIAGNOSTICS");
    let rt_counts = std::env::var_os("CARGO_FEATURE_DIAGNOSTICS").is_some();
    let Ok(entries) = std::fs::read_dir(&sources) else {
        return out;
    };
    let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    files.sort();
    std::fs::create_dir_all(&out).unwrap_or_else(|e| panic!("{}: {e}", out.display()));
    // Remove retired `-Od` sidecar folder if left behind by an earlier build.
    let stale_od = out.join("nvidia-od");
    if stale_od.exists() {
        let _ = std::fs::remove_dir_all(&stale_od);
    }
    let flags_path = out.join(".compile-flags");
    let flags_tag = format!("16bit=1;o3=1;rt_counts={}\n", u8::from(rt_counts));
    let flags_changed = std::fs::read_to_string(&flags_path).ok().as_deref() != Some(flags_tag.as_str());
    let compiler = dxc();
    if compiler.is_file() {
        println!("cargo:rerun-if-changed={}", compiler.display());
    }
    let mut include = None;
    newest_include(&shaders, &mut include);
    if compiler.is_file() {
        include = include.max(modified(&compiler));
    }
    include = include.max(modified(&Path::new(env!("CARGO_MANIFEST_DIR")).join("build.rs")));
    let mut failed: Vec<String> = Vec::new();
    let mut jobs: Vec<(&Path, PathBuf, &'static str, Option<u32>)> = Vec::new();
    for path in &files {
        let (Some(name), Some(kind)) =
            (path.file_stem().and_then(|s| s.to_str()), path.extension().and_then(|e| e.to_str()))
        else {
            continue;
        };
        if !matches!(kind, "hlsl" | "views" | "interface") {
            continue;
        }
        let Some(profile) = profile(name) else {
            failed.push(format!("{}: not named <16 hex digits>.<compute|pixel|vertex|mesh>.{kind}", path.display()));
            continue;
        };
        let from = modified(path);
        if kind != "hlsl" {
            let to = out.join(format!("{name}.{kind}"));
            if modified(&to) < from
                && let Err(e) = std::fs::copy(path, &to)
            {
                failed.push(format!("{}: {e}", to.display()));
            }
            continue;
        }
        let source = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let uses_layout = source.lines().any(|line| {
            line.trim_start().starts_with("#include") && line.contains("view_heap_layout.hlsli")
        });
        let variants: Vec<(PathBuf, Option<u32>)> = [(out.clone(), uses_layout.then_some(1_000_000))]
            .into_iter()
            .chain(uses_layout.then(|| (out.join("heap-2097152"), Some(2_097_152))))
            .collect();
        for (dir, heap_size) in variants {
            std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
            let to = dir.join(format!("{name}.dxil"));
            if !flags_changed
                && modified(&to).is_some_and(|made| Some(made) >= from && Some(made) >= include)
            {
                continue;
            }
            jobs.push((path.as_path(), to, profile, heap_size));
        }
    }
    if !jobs.is_empty() {
        // Largest sources first so the longest compiles start immediately across workers.
        jobs.sort_by_cached_key(|(from, ..)| std::cmp::Reverse(std::fs::metadata(from).map_or(0, |m| m.len())));
        let workers = parallel_jobs().min(jobs.len());
        let next = AtomicUsize::new(0);
        let compile_failed = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&(from, ref to, profile, heap_size)) = jobs.get(index) else {
                            break;
                        };
                        if let Err(e) = compile(&compiler, from, to, profile, heap_size, rt_counts) {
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
    assert!(failed.is_empty(), "replacement shaders:\n{}", failed.join("\n"));
    if flags_changed {
        std::fs::write(&flags_path, flags_tag).unwrap_or_else(|e| panic!("{}: {e}", flags_path.display()));
    }
    out
}

fn emit_embedded_shader_replace(out: &Path) {
    let abs_out = std::path::absolute(out).unwrap_or_else(|_| out.to_path_buf());
    let mut code = String::from(
        "pub(super) struct EmbeddedDir {\n\
         \x20   pub sub: &'static str,\n\
         \x20   pub files: &'static [(&'static str, &'static [u8])],\n\
         }\n\n\
         pub(super) static EMBEDDED_DIRS: &[EmbeddedDir] = &[\n",
    );
    for sub in ["", "heap-2097152"] {
        let dir = if sub.is_empty() { abs_out.clone() } else { abs_out.join(sub) };
        let mut entries: Vec<(String, PathBuf)> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let path = e.path();
                if !path.is_file() {
                    return None;
                }
                let name = path.file_name()?.to_str()?.to_owned();
                if name.ends_with(".part") || name.starts_with('.') {
                    return None;
                }
                Some((name, path))
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let _ = writeln!(code, "    EmbeddedDir {{");
        let _ = writeln!(code, "        sub: {sub:?},");
        let _ = writeln!(code, "        files: &[");
        for (name, path) in entries {
            let abs = path.to_string_lossy();
            let _ = writeln!(code, "            ({name:?}, include_bytes!({abs:?})),");
        }
        let _ = writeln!(code, "        ],");
        let _ = writeln!(code, "    }},");
    }
    code.push_str("];\n");

    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let dest = out_dir.join("embedded_shader_replace.rs");
    if std::fs::read_to_string(&dest).ok().as_deref() != Some(code.as_str()) {
        std::fs::write(&dest, code).unwrap_or_else(|e| panic!("{}: {e}", dest.display()));
    }
}
