//! Exports the two data symbols the D3D12 loader reads to pick the Agility
//! SDK's runtime (`src/agility.rs`) and exposes `VICTORY_BUILD` for `--version`.
//!
//! Replacement shader compilation (`shaders/replace/` -> `target/shader-replace/`)
//! and embedding happen in `crates/victory-gpu/build.rs`.

use std::process::Command;

fn source_commit() {
    println!("cargo:rerun-if-env-changed=VICTORY_COMMIT");
    println!("cargo:rerun-if-env-changed=VICTORY_BUILD");
    let git = |args: &[&str]| -> Option<String> {
        let out = Command::new("git").args(args).output().ok()?;
        let text = String::from_utf8(out.stdout).ok()?;
        (out.status.success() && !text.trim().is_empty()).then(|| text.trim().to_owned())
    };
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

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=VICTORY_BUILD_NAME");
    println!("cargo:rerun-if-env-changed=VICTORY_BUILD_ID");
    source_commit();
    let build = std::env::var("VICTORY_BUILD_NAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("VICTORY_BUILD").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| "v2026.12.17-ma.5".to_owned());
    println!("cargo:rustc-env=VICTORY_BUILD={build}");
    let id = std::env::var("VICTORY_BUILD_ID").ok().filter(|v| !v.is_empty());
    println!("cargo:rustc-env=VICTORY_BUILD_ID={}", id.unwrap_or(build));

    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKVersion,DATA");
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKPath,DATA");
        println!("cargo:rustc-link-arg-bins=/INCLUDE:_tls_used");
        println!("cargo:rustc-link-arg-bins=/INCLUDE:victory_agility_tls_callback");
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:d3d12.dll");
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
    }
}
