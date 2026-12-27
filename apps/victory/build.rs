//! Exports the two data symbols the D3D12 loader reads to pick the Agility
//! SDK's runtime (`src/agility.rs`) and exposes `VICTORY_BUILD` for `--version`.
//!
//! Replacement shader compilation (`shaders/replace/` -> `target/shader-replace/`)
//! and embedding happen in `crates/victory-gpu/build.rs`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    (out.status.success() && !text.trim().is_empty()).then(|| text.trim().to_owned())
}

fn source_commit() {
    println!("cargo:rerun-if-env-changed=VICTORY_COMMIT");
    println!("cargo:rerun-if-env-changed=VICTORY_BUILD");
    for file in ["HEAD", "logs/HEAD"] {
        if let Some(path) = git(&["rev-parse", "--git-path", file]) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    let commit = std::env::var("VICTORY_COMMIT")
        .ok()
        .filter(|c| !c.trim().is_empty())
        .or_else(|| {
            let commit = git(&["rev-parse", "--short=12", "HEAD"])?;
            let dirty = Command::new("git")
                .args(["diff", "--quiet", "HEAD"])
                .status()
                .is_ok_and(|s| !s.success());
            Some(if dirty { format!("{commit}-dirty") } else { commit })
        })
        .unwrap_or_else(|| "unknown".to_owned());
    let commit: String = commit
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
        .collect();
    println!("cargo:rustc-env=VICTORY_COMMIT_BUILT={commit}");
}

fn parse_numeric_version(build: &str) -> (u16, u16, u16, u16) {
    let s = build.trim();
    let s = s.strip_prefix('v').unwrap_or(s);
    let Some((date, rev)) = s.split_once("-ma.") else {
        return (0, 0, 0, 0);
    };
    let mut parts = date.split('.');
    let (Some(y), Some(m), Some(d), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return (0, 0, 0, 0);
    };
    if let (Ok(y), Ok(m), Ok(d), Ok(n)) = (y.parse::<u16>(), m.parse::<u16>(), d.parse::<u16>(), rev.parse::<u16>()) {
        (y, m, d, n)
    } else {
        (0, 0, 0, 0)
    }
}

fn escape_rc_string(s: &str, gnu: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\r' | '\n' => {}
            '\\' => out.push_str("\\\\"),
            // MSVC rc.exe escapes embedded quotes as `""`; GNU windres uses `\"`.
            '"' => out.push_str(if gnu { "\\\"" } else { "\"\"" }),
            other => out.push(other),
        }
    }
    out
}

fn find_in_path(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(windows)]
fn parse_kit_version(path: &Path) -> Vec<u32> {
    path.parent()
        .and_then(|x64| x64.parent())
        .and_then(|ver| ver.file_name())
        .and_then(|s| s.to_str())
        .map(|s| s.split('.').filter_map(|p| p.parse::<u32>().ok()).collect())
        .unwrap_or_default()
}

fn find_rc() -> Option<PathBuf> {
    if let Some(named) = std::env::var_os("RC").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(named));
    }
    if let Some(found) = find_in_path(&["rc.exe"]) {
        return Some(found);
    }
    #[cfg(windows)]
    {
        let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
        let mut found: Vec<PathBuf> = std::fs::read_dir(kits)
            .into_iter()
            .flatten()
            .flatten()
            .map(|version| version.path().join("x64").join("rc.exe"))
            .filter(|exe| exe.is_file())
            .collect();
        found.sort_by(|a, b| parse_kit_version(a).cmp(&parse_kit_version(b)).then_with(|| a.cmp(b)));
        if let Some(newest) = found.pop() {
            return Some(newest);
        }
    }
    None
}

fn find_windres() -> Option<PathBuf> {
    if let Some(named) = std::env::var_os("WINDRES").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(named));
    }
    find_in_path(&[
        "windres.exe",
        "x86_64-w64-mingw32-windres.exe",
        "windres",
        "x86_64-w64-mingw32-windres",
    ])
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-check-cfg=cfg(pgo_flush)");
    println!("cargo:rerun-if-env-changed=VICTORY_BUILD_NAME");
    println!("cargo:rerun-if-env-changed=VICTORY_BUILD_ID");
    println!("cargo:rerun-if-env-changed=RC");
    println!("cargo:rerun-if-env-changed=WINDRES");
    source_commit();
    let build = std::env::var("VICTORY_BUILD_NAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("VICTORY_BUILD").ok().filter(|s| !s.trim().is_empty()))
        .or_else(|| git(&["describe", "--tags", "--exact-match", "HEAD"]))
        .unwrap_or_else(|| "dev".to_owned());
    println!("cargo:rustc-env=VICTORY_BUILD={build}");
    let id = std::env::var("VICTORY_BUILD_ID").ok().filter(|v| !v.is_empty());
    println!("cargo:rustc-env=VICTORY_BUILD_ID={}", id.unwrap_or_else(|| build.clone()));

    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKVersion,DATA");
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKPath,DATA");
        println!("cargo:rustc-link-arg-bins=/INCLUDE:_tls_used");
        println!("cargo:rustc-link-arg-bins=/INCLUDE:victory_agility_tls_callback");
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:d3d12.dll");
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
    }

    embed_icon_and_version(&build);
}

fn embed_icon_and_version(build: &str) {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let icon = Path::new(&manifest_dir)
        .join("..")
        .join("..")
        .join("launcher")
        .join("apps")
        .join("victory-deck")
        .join("assets")
        .join("icon.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    if !icon.is_file() {
        return;
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let Ok(out_dir) = std::env::var("OUT_DIR") else {
        return;
    };
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let is_gnu = target_env == "gnu";
    if target_env != "msvc" && !is_gnu {
        return;
    }
    let icon_rc = escape_rc_string(&icon.to_string_lossy().replace('\\', "/"), is_gnu);
    let build_rc = escape_rc_string(build, is_gnu);
    let (v0, v1, v2, v3) = parse_numeric_version(build);
    let rc_path = Path::new(&out_dir).join("victory.rc");
    let rc_text = format!(
        "1 ICON \"{icon_rc}\"\n\
         1 VERSIONINFO\n\
         FILEVERSION {v0},{v1},{v2},{v3}\n\
         PRODUCTVERSION {v0},{v1},{v2},{v3}\n\
         FILEOS 0x40004\n\
         FILETYPE 0x1\n\
         BEGIN\n\
           BLOCK \"StringFileInfo\"\n\
           BEGIN\n\
             BLOCK \"040904B0\"\n\
             BEGIN\n\
               VALUE \"CompanyName\", \"MahanYTT\"\n\
               VALUE \"FileDescription\", \"VIctory-MA Launcher & Runtime\"\n\
               VALUE \"FileVersion\", \"{build_rc}\"\n\
               VALUE \"InternalName\", \"victory\"\n\
               VALUE \"OriginalFilename\", \"victory.exe\"\n\
               VALUE \"ProductName\", \"VIctory-MA\"\n\
               VALUE \"ProductVersion\", \"{build_rc}\"\n\
             END\n\
           END\n\
           BLOCK \"VarFileInfo\"\n\
           BEGIN\n\
             VALUE \"Translation\", 0x409, 1200\n\
           END\n\
         END\n"
    );
    if let Err(e) = std::fs::write(&rc_path, rc_text) {
        println!("cargo:warning=failed to write {}: {e}", rc_path.display());
        return;
    }
    if target_env == "msvc" {
        let Some(rc) = find_rc() else {
            println!("cargo:warning=rc.exe not found (set RC or install Windows SDK); skipping icon and version resource");
            return;
        };
        let res_path = Path::new(&out_dir).join("victory.res");
        match Command::new(&rc)
            .args([
                "/nologo",
                "/fo",
                &res_path.to_string_lossy(),
                &rc_path.to_string_lossy(),
            ])
            .output()
        {
            Ok(out) if out.status.success() => {
                println!("cargo:rustc-link-arg-bins={}", res_path.display());
            }
            Ok(out) => {
                let msg = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
                println!(
                    "cargo:warning={} failed ({}): {}",
                    rc.display(),
                    out.status,
                    msg.trim()
                );
            }
            Err(e) => {
                println!("cargo:warning=failed to run {}: {e}", rc.display());
            }
        }
    } else if is_gnu {
        let Some(windres) = find_windres() else {
            println!("cargo:warning=windres not found (set WINDRES or install mingw-w64 binutils); skipping icon and version resource");
            return;
        };
        let res_path = Path::new(&out_dir).join("victory.res");
        match Command::new(&windres)
            .args([
                "-i",
                &rc_path.to_string_lossy(),
                "-O",
                "coff",
                "-o",
                &res_path.to_string_lossy(),
            ])
            .output()
        {
            Ok(out) if out.status.success() => {
                println!("cargo:rustc-link-arg-bins={}", res_path.display());
            }
            Ok(out) => {
                let msg = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
                println!(
                    "cargo:warning={} failed ({}): {}",
                    windres.display(),
                    out.status,
                    msg.trim()
                );
            }
            Err(e) => {
                println!("cargo:warning=failed to run {}: {e}", windres.display());
            }
        }
    }
}
