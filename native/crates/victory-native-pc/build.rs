// SPDX-License-Identifier: GPL-3.0-or-later
// Rebuild VIctory Native's helper shaders from the recipes in shaders/*.hlsl.
// These are independent of the player's offline render.pack.
use std::env;
use std::path::PathBuf;
use std::process::Command;

const SHADERS: &[(&str, &str, &str)] = &[
    ("quad_mask.hlsl", "quad_mask.dxil", "-T ps_6_0 -E main"),
    ("rays.hlsl", "rays_triangles.dxil", "-T cs_6_6 -E triangles"),
    ("rays.hlsl", "rays_corners.dxil", "-T cs_6_6 -E corners"),
    ("rays.hlsl", "rays_positions.dxil", "-T cs_6_6 -E positions"),
    ("rays.hlsl", "rays_instances.dxil", "-T cs_6_6 -E instances"),
    ("rectangles.hlsl", "rectangles.dxil", "-T gs_6_0 -E main"),
    (
        "rectangles.hlsl",
        "rectangles_c4_t2.dxil",
        "-T gs_6_0 -E main -D COLOUR=float4 -D FIRST=float2",
    ),
    (
        "rectangles.hlsl",
        "rectangles_t2.dxil",
        "-T gs_6_0 -E main -D FIRST=float2",
    ),
    (
        "rectangles.hlsl",
        "rectangles_t4.dxil",
        "-T gs_6_0 -E main -D FIRST=float4",
    ),
    (
        "rectangles.hlsl",
        "rectangles_t4_t4.dxil",
        "-T gs_6_0 -E main -D FIRST=float4 -D SECOND=float4",
    ),
    (
        "sampler_places.hlsl",
        "sampler_places.dxil",
        "-T cs_6_0 -E main",
    ),
    ("screen.hlsl", "screen_corner.dxil", "-T vs_6_6 -E corner"),
    ("screen.hlsl", "screen_texel.dxil", "-T ps_6_6 -E texel"),
    ("screen.hlsl", "screen_pane.dxil", "-T ps_6_6 -E pane"),
    ("sheet.hlsl", "sheet_range.dxil", "-T cs_6_6 -E range"),
    ("sheet.hlsl", "sheet_tile.dxil", "-T cs_6_6 -E tile"),
    ("wake.hlsl", "wake.dxil", "-T cs_6_0 -E main"),
];

fn find_dxc() -> PathBuf {
    if let Some(named) = env::var_os("DXC").filter(|d| !d.is_empty()) {
        return named.into();
    }
    #[cfg(windows)]
    {
        let kits = std::path::Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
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

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let dxc = find_dxc();
    println!("cargo:rustc-env=VICTORY_NATIVE_DXC={}", dxc.display());
    println!("cargo:rerun-if-env-changed=DXC");
    println!("cargo:rerun-if-changed=shaders");
    // A different compiler can change DXIL even when the recipe is identical.
    if dxc.is_absolute() {
        println!("cargo:rerun-if-changed={}", dxc.to_string_lossy());
    } else {
        println!("cargo:rerun-if-env-changed=PATH");
    }
    for &(input, output, options) in SHADERS {
        let status = Command::new(&dxc)
            .args(options.split_ascii_whitespace())
            .arg("-Fo")
            .arg(out.join(output))
            .arg(PathBuf::from("shaders").join(input))
            .status()
            .expect("Install the DirectX Shader Compiler or set DXC to its executable");
        assert!(
            status.success(),
            "DXC failed to compile {output} from {input}"
        );
    }
}
