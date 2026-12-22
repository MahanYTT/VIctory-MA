//! Embeds `assets/icon.ico` + Windows VERSIONINFO into `victory-deck.exe`.
//! Works on MSVC (`rc.exe`), GNU, and LLVM-MinGW (`windres`) with zero extra crates.

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=assets/icon.rc");

    #[cfg(target_os = "windows")]
    {
        let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR missing");
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR missing");
        let rc_path = format!("{manifest_dir}/assets/icon.rc");
        let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

        if target_env == "msvc" {
            let res_path = format!("{out_dir}/icon.res");
            if let Ok(status) = std::process::Command::new("rc.exe")
                .args(["/nologo", "/fo", &res_path, &rc_path])
                .status()
                && status.success()
            {
                println!("cargo:rustc-link-arg-bins={res_path}");
            }
        } else {
            let obj_path = format!("{out_dir}/icon.o");
            for tool in [
                "x86_64-w64-mingw32-windres",
                "llvm-windres",
                "windres",
            ] {
                if let Ok(status) = std::process::Command::new(tool)
                    .current_dir(&manifest_dir)
                    .args(["-i", "assets/icon.rc", "-o", &obj_path, "-O", "coff"])
                    .status()
                    && status.success()
                {
                    println!("cargo:rustc-link-arg-bins={obj_path}");
                    break;
                }
            }
        }
    }
}
