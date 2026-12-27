//! Compiles D3D12 Memory Allocator (`d3d12ma/`), compiles replacement shaders
//! when missing or outdated (`shaders/replace/` -> `target/shader-replace/`),
//! and embeds compiled replacement containers and sidecars directly into
//! `victory-gpu` so standalone `victory.exe` works without external folders.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::SystemTime;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=d3d12ma");
    println!("cargo:rerun-if-env-changed=VICTORY_BUILD_NAME");
    println!("cargo:rerun-if-env-changed=VICTORY_BUILD");
    let build = std::env::var("VICTORY_BUILD_NAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("VICTORY_BUILD").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| "v2026.12.19-ma.3".to_owned());
    println!("cargo:rustc-env=VICTORY_BUILD={build}");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut build = cc::Build::new();
        build
            .cpp(true)
            .std("c++17")
            // Avoid MSVC 17.10+ constexpr std::mutex ABI break (0xc0000005 in MSVCP140.dll!_Mtx_lock
            // on machines with Visual C++ Redistributable < 14.40).
            .define("_DISABLE_CONSTEXPR_MUTEX_CONSTRUCTOR", None)
            .include("d3d12ma")
            .file("d3d12ma/D3D12MemAlloc.cpp")
            .file("d3d12ma/shim.cpp")
            .warnings(false);
        if build.get_compiler().is_like_msvc() {
            build.flag("/EHsc");
        }
        build.compile("victory_d3d12ma");
        // Keep MSVC's SEH in plain C, separate from the C++ shim's /EHsc.
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
            && std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86_64")
        {
            cc::Build::new().file("d3d12ma/seh_guard.c").compile("victory_seh_guard");
        }
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu") {
            println!("cargo:rustc-link-lib=uuid");
        }
    }

    let out = replacements();
    emit_embedded_shader_replace(&out);
}

const STAGES: [(&str, &str); 4] = [("compute", "cs_6_6"), ("pixel", "ps_6_6"), ("vertex", "vs_6_6"), ("mesh", "ms_6_6")];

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
    if let Some(named) = std::env::var_os("DXC").filter(|d| !d.is_empty()) {
        return named.into();
    }
    #[cfg(windows)]
    {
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
    "dxc".into()
}

fn compile(dxc: &Path, from: &Path, to: &Path, profile: &str, opt: &str) -> Result<(), String> {
    let part = to.with_extension("dxil.part");
    let run = Command::new(dxc)
        .args(["-nologo", "-T", profile, "-E", "main", "-HV", "2021", opt, "-Qstrip_reflect"])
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
    std::env::var("NUM_JOBS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(4)
        .clamp(1, 8)
}

fn compile_pending(jobs: Vec<(&Path, PathBuf, &str, &str)>, failed: &mut Vec<String>) {
    if jobs.is_empty() {
        return;
    }
    let compiler = dxc();
    let workers = parallel_jobs().min(jobs.len());
    let queue = Mutex::new(jobs.into_iter());
    let worker = || {
        std::iter::from_fn(|| queue.lock().unwrap().next())
            .filter_map(|(from, to, profile, opt)| compile(&compiler, from, &to, profile, opt).err())
            .collect::<Vec<_>>()
    };
    std::thread::scope(|scope| {
        let others: Vec<_> = (1..workers).map(|_| scope.spawn(worker)).collect();
        failed.extend(worker());
        for handle in others {
            failed.extend(handle.join().unwrap());
        }
    });
    failed.sort_unstable();
}

fn replacements() -> PathBuf {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap();
    let shaders = repo.join("shaders");
    let sources = shaders.join("replace");
    let out = repo.join("target").join("shader-replace");
    println!("cargo:rerun-if-changed={}", shaders.display());
    println!("cargo:rerun-if-changed={}", out.display());
    println!("cargo:rerun-if-env-changed=DXC");
    println!("cargo:rerun-if-env-changed=VICTORY_DXC_JOBS");
    let Ok(entries) = std::fs::read_dir(&sources) else {
        return out;
    };
    let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    files.sort();
    std::fs::create_dir_all(&out).unwrap_or_else(|e| panic!("{}: {e}", out.display()));
    let guard = std::fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(repo.join("target").join("shader-replace.lock"))
        .expect("open shader replacement build lock");
    #[allow(clippy::incompatible_msrv)]
    guard.lock().expect("lock shader replacement outputs");
    let mut include = None;
    newest_include(&shaders, &mut include);
    let mut jobs = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut active_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for path in &files {
        let (Some(name), Some(kind)) =
            (path.file_stem().and_then(|s| s.to_str()), path.extension().and_then(|e| e.to_str()))
        else {
            continue;
        };
        if !matches!(kind, "hlsl" | "views" | "interface" | "cbvs" | "srvs" | "tsrvs" | "tuavs") {
            continue;
        }
        let Some(profile) = profile(name) else {
            failed.push(format!("{}: not named <16 lower-case hex digits>.<stage>.{kind}", path.display()));
            continue;
        };
        let from = modified(path);
        if kind != "hlsl" {
            let fname = format!("{name}.{kind}");
            active_names.insert(fname.clone());
            let to = out.join(&fname);
            if modified(&to).is_some_and(|made| Some(made) >= from) {
                continue;
            }
            if let Err(e) = std::fs::copy(path, &to) {
                failed.push(format!("{}: {e}", to.display()));
            }
            continue;
        }
        let fname = format!("{name}.dxil");
        active_names.insert(fname.clone());
        let to = out.join(&fname);
        if !modified(&to).is_some_and(|made| Some(made) >= from && Some(made) >= include) {
            jobs.push((path.as_path(), to, profile, "-O3"));
        }
        if name == "191ecaed66eea3b1.compute" {
            let od_dir = out.join("nvidia-od");
            std::fs::create_dir_all(&od_dir).unwrap_or_else(|e| panic!("{}: {e}", od_dir.display()));
            let od_to = od_dir.join(&fname);
            if !modified(&od_to).is_some_and(|made| Some(made) >= from && Some(made) >= include) {
                jobs.push((path.as_path(), od_to, profile, "-Od"));
            }
        }
    }
    let smooth_src = shaders.join("smooth").join("b1eb5db361c10621.compute.hlsl");
    if smooth_src.is_file() {
        let smooth_dir = out.join("smooth");
        std::fs::create_dir_all(&smooth_dir).unwrap_or_else(|e| panic!("{}: {e}", smooth_dir.display()));
        let smooth_to = smooth_dir.join("b1eb5db361c10621.compute.dxil");
        let from = modified(&smooth_src);
        if !modified(&smooth_to).is_some_and(|made| Some(made) >= from && Some(made) >= include) {
            jobs.push((smooth_src.as_path(), smooth_to, "cs_6_6", "-O3"));
        }
    }
    let stale_wide = out.join("heap-2097152");
    if stale_wide.exists() {
        let _ = std::fs::remove_dir_all(&stale_wide);
    }
    if let Ok(existing) = std::fs::read_dir(&out) {
        for entry in existing.flatten() {
            let p = entry.path();
            if p.is_file()
                && let Some(n) = p.file_name().and_then(|s| s.to_str())
                && !active_names.contains(n)
                && !n.ends_with(".part")
            {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    compile_pending(jobs, &mut failed);
    assert!(failed.is_empty(), "replacement shaders:\n{}", failed.join("\n"));
    out
}

fn emit_embedded_shader_replace(out: &Path) {
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR set by Cargo"));
    let dest = out_dir.join("embedded_shader_replace.rs");
    let abs_out = std::fs::canonicalize(out).unwrap_or_else(|_| out.to_path_buf());
    let mut code = String::from(
        "// Auto-generated by crates/victory-gpu/build.rs — embedded compiled replacement shaders.\n\
         pub(super) struct EmbeddedDir {\n\
             pub(super) subdir: &'static str,\n\
             pub(super) files: &'static [(&'static str, &'static [u8])],\n\
         }\n\n\
         pub(super) static EMBEDDED_DIRS: &[EmbeddedDir] = &[\n",
    );
    for sub in ["", "nvidia-od", "smooth"] {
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
        let _ = writeln!(code, "    EmbeddedDir {{ subdir: {sub:?}, files: &[");
        for (name, path) in &entries {
            let p_str = path.to_string_lossy().replace('\\', "/");
            let _ = writeln!(code, "        ({name:?}, include_bytes!({p_str:?})),");
        }
        code.push_str("    ] },\n");
    }
    code.push_str("];\n");
    let unchanged = std::fs::read_to_string(&dest).ok().as_deref() == Some(code.as_str());
    if !unchanged {
        std::fs::write(&dest, code).unwrap_or_else(|e| panic!("{}: {e}", dest.display()));
    }
}
