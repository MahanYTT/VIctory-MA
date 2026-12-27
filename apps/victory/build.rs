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
    println!("cargo:rerun-if-env-changed=VICTORY_EMBED_NATIVE");
    println!("cargo:rerun-if-env-changed=VICTORY_EMBED_NATIVE_DIR");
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
    embed_native_bundle();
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

const NATIVE_BUNDLE_MAGIC: &[u8; 8] = b"VNBNDL01";
const NATIVE_BUNDLE_FILES: [&str; 5] = [
    "victory-native.exe",
    "victory-native-host.exe",
    "victory_native_game.dll",
    "victory-shadermaker.exe",
    "victory-packtool.exe",
];

fn embed_native_bundle() {
    let Ok(out_dir) = std::env::var("OUT_DIR") else {
        return;
    };
    let out_path = Path::new(&out_dir).join("native_bundle.bin");
    let stamp_path = Path::new(&out_dir).join("native_bundle.stamp");

    let disabled = std::env::var("VICTORY_EMBED_NATIVE")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"));
    if disabled {
        write_empty_bundle(&out_path, &stamp_path);
        return;
    }

    let explicit_dir = std::env::var_os("VICTORY_EMBED_NATIVE_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let profile = std::env::var("PROFILE").unwrap_or_default();
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let default_dir = Path::new(&manifest_dir)
        .join("..")
        .join("..")
        .join("native")
        .join("target")
        .join("release");

    let source_dir = if let Some(dir) = explicit_dir {
        for name in NATIVE_BUNDLE_FILES {
            let p = dir.join(name);
            assert!(
                p.is_file(),
                "VICTORY_EMBED_NATIVE_DIR={} is missing {name}",
                dir.display()
            );
        }
        Some(dir)
    } else if profile == "release"
        && NATIVE_BUNDLE_FILES.iter().all(|name| default_dir.join(name).is_file())
    {
        Some(default_dir)
    } else {
        None
    };

    let Some(dir) = source_dir else {
        write_empty_bundle(&out_path, &stamp_path);
        return;
    };

    let mut stamp = String::new();
    for name in NATIVE_BUNDLE_FILES {
        let path = dir.join(name);
        println!("cargo:rerun-if-changed={}", path.display());
        let meta = std::fs::metadata(&path).expect("native tool metadata");
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        stamp.push_str(&format!("{name}:{}:{modified}\n", meta.len()));
    }

    if out_path.is_file()
        && std::fs::read_to_string(&stamp_path).is_ok_and(|prev| prev == stamp)
    {
        return;
    }

    let mut archive = Vec::new();
    archive.extend_from_slice(NATIVE_BUNDLE_MAGIC);
    archive.extend_from_slice(&(NATIVE_BUNDLE_FILES.len() as u32).to_le_bytes());
    for name in NATIVE_BUNDLE_FILES {
        let path = dir.join(name);
        let raw = std::fs::read(&path).expect("reading native tool binary");
        let raw_len = u32::try_from(raw.len()).expect("native tool exceeds 4 GiB");
        let hash = fnv1a64(&raw);
        let comp = lz4_compress(&raw);
        let comp_len = u32::try_from(comp.len()).expect("compressed native tool exceeds 4 GiB");
        archive.extend_from_slice(&(name.len() as u16).to_le_bytes());
        archive.extend_from_slice(name.as_bytes());
        archive.extend_from_slice(&raw_len.to_le_bytes());
        archive.extend_from_slice(&hash.to_le_bytes());
        archive.extend_from_slice(&comp_len.to_le_bytes());
        archive.extend_from_slice(&comp);
    }

    std::fs::write(&out_path, &archive).expect("writing native_bundle.bin");
    std::fs::write(&stamp_path, &stamp).expect("writing native_bundle.stamp");
}

fn write_empty_bundle(out_path: &Path, stamp_path: &Path) {
    if !out_path.is_file() || std::fs::metadata(out_path).is_ok_and(|m| m.len() != 0) {
        let _ = std::fs::write(out_path, []);
    }
    let _ = std::fs::remove_file(stamp_path);
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn lz4_compress(src: &[u8]) -> Vec<u8> {
    if src.is_empty() {
        return Vec::new();
    }
    const MFLIMIT: usize = 12;
    const LAST_LITERALS: usize = 5;
    const MAX_DIST: usize = 65_535;
    const HASH_BITS: usize = 16;

    let mut out = Vec::with_capacity(src.len() / 2 + 64);
    let emit_len = |out: &mut Vec<u8>, mut extra: usize| {
        while extra >= 255 {
            out.push(255);
            extra -= 255;
        }
        out.push(extra as u8);
    };

    let mut anchor = 0usize;
    if src.len() >= MFLIMIT {
        let mut table = vec![0u32; 1 << HASH_BITS];
        let limit = src.len() - MFLIMIT;
        let match_limit = src.len() - LAST_LITERALS;
        let mut ip = 0usize;
        while ip <= limit {
            let v = u32::from_le_bytes([src[ip], src[ip + 1], src[ip + 2], src[ip + 3]]);
            let h = (v.wrapping_mul(2_654_435_761) >> (32 - HASH_BITS)) as usize;
            let cand = table[h] as usize;
            table[h] = ip as u32;
            if ip > cand && ip - cand <= MAX_DIST && src[cand..cand + 4] == src[ip..ip + 4] {
                let lit_len = ip - anchor;
                let mut mlen = 4usize;
                while ip + mlen < match_limit && src[cand + mlen] == src[ip + mlen] {
                    mlen += 1;
                }
                let extra_mlen = mlen - 4;
                out.push(((lit_len.min(15) as u8) << 4) | (extra_mlen.min(15) as u8));
                if lit_len >= 15 {
                    emit_len(&mut out, lit_len - 15);
                }
                out.extend_from_slice(&src[anchor..ip]);
                out.extend_from_slice(&((ip - cand) as u16).to_le_bytes());
                if extra_mlen >= 15 {
                    emit_len(&mut out, extra_mlen - 15);
                }
                ip += mlen;
                anchor = ip;
                continue;
            }
            ip += 1;
        }
    }
    let lit_len = src.len() - anchor;
    out.push((lit_len.min(15) as u8) << 4);
    if lit_len >= 15 {
        emit_len(&mut out, lit_len - 15);
    }
    out.extend_from_slice(&src[anchor..]);
    out
}
