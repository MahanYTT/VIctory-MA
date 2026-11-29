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
    // report the same CalVer release tag (e.g. `v2026.11.29-next.1`) instead of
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
}