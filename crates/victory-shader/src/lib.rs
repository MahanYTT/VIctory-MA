//! Xbox Series shaders to host shaders.
//!
//! An Xbox Series shader is a standard DXBC container ([`dxbc`]). Its `DXIL`
//! part ([`dxil`]) may carry Xbox additions around the LLVM bitcode: an
//! `XDAT` table before it indexing blobs after it, among them `xbop`
//! (compiler options) and the zlib-compressed GFX10 code. The bitcode may use
//! console-only intrinsics, so the GFX10 code is translated in general.

pub mod bvh;
pub(crate) mod det;
pub mod dxbc;
pub mod dxil;
pub mod emit;
pub mod gfx10;
pub mod io;
pub mod ir;
pub mod native;
pub mod resource;
pub mod spill;
pub mod structure;
pub mod wide_tiles;

pub use dxbc::{Container, FourCC, Part};
pub use dxil::{DxilProgram, ShaderKind, XboxExtras};
pub use native::{
    HwStage, NativeProgram, ResourceType, RootParam, RootType, UsedResource, native_programs,
};

// Adapted from hodenbaer's #1505 (bbc4959765855a2c1938f800e5d4c37eae6aa3af).
/// Pipeline workers catch translation panics and reuse the thread. Restore
/// each temporary mode on unwind too, before another shader can inherit it.
fn with_translation_setting<T: Copy + 'static, R>(
    key: &'static std::thread::LocalKey<std::cell::Cell<T>>,
    value: T,
    f: impl FnOnce() -> R,
) -> R {
    struct Restore<'a, T: Copy>(&'a std::cell::Cell<T>, T);
    impl<T: Copy> Drop for Restore<'_, T> {
        fn drop(&mut self) {
            self.0.set(self.1);
        }
    }

    key.with(|cell| {
        let _restore = Restore(cell, cell.replace(value));
        f()
    })
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ShaderError {
    #[error("not a DXBC container")]
    NotDxbc,
    #[error("malformed shader: {0}")]
    Malformed(&'static str),
    #[error("GFX10 code at {offset:#x}: {reason}")]
    Isa { offset: usize, reason: &'static str },
    /// Valid code the translator cannot handle yet: an opcode name or a construct.
    #[error("GFX10 code at {offset:#x}: {what} is not supported")]
    Unsupported { offset: usize, what: &'static str },
}

/// The translator's own sources, by which translations kept on disk tell
/// whether this translator made them (`victory-gpu` `shader_cache`): a
/// rebuild that changed no file here keeps them (the fork radeon,
/// 4436f8f1). Every source file of the crate but the data files of the
/// rules by hash (`emit/by_hash/*.rs` and `emit/sites/table.rs`, the
/// tables read by the code of `emit::by_hash` and `emit::sites`): each
/// translation is kept by what of them applies to its program instead
/// ([`emit::rules_for`]).
pub fn sources() -> &'static [&'static str] {
    &[
        include_str!("bvh.rs"),
        include_str!("det.rs"),
        include_str!("dxbc.rs"),
        include_str!("dxil.rs"),
        include_str!("emit/abi.rs"),
        include_str!("emit/alike.rs"),
        include_str!("emit/bitcode.rs"),
        include_str!("emit/bitcode/load_vec.rs"),
        include_str!("emit/bitcode/loops.rs"),
        include_str!("emit/bitcode/mesh_fold.rs"),
        include_str!("emit/bitcode/opt.rs"),
        include_str!("emit/bitcode/opt/amd_branches.rs"),
        include_str!("emit/bitcode/opt/blackwell_cliff_table.rs"),
        include_str!("emit/bitcode/opt/blackwell_reg.rs"),
        include_str!("emit/bitcode/opt/bounded_loops.rs"),
        include_str!("emit/bitcode/opt/cbv_remat.rs"),
        include_str!("emit/bitcode/opt/flm3.rs"),
        include_str!("emit/bitcode/opt/flm_bounds.rs"),
        include_str!("emit/bitcode/opt/gfx_flow.rs"),
        include_str!("emit/bitcode/opt/guarded.rs"),
        include_str!("emit/bitcode/opt/loop_guard_break.rs"),
        include_str!("emit/bitcode/opt/mesh_fold_v2.rs"),
        include_str!("emit/bitcode/opt/phi_forwarders.rs"),
        include_str!("emit/bitcode/opt/pressure.rs"),
        include_str!("emit/bitcode/opt/resolve_reads.rs"),
        include_str!("emit/bitcode/opt/trial.rs"),
        include_str!("emit/bitcode/opt/use_recompute.rs"),
        include_str!("emit/bitcode/opt/use_recompute/measured.rs"),
        include_str!("emit/bitcode/opt/values.rs"),
        include_str!("emit/bitcode/opt/values/audit.rs"),
        // A single-wave compute group with a divergent loop barrier can need
        // lane pairs even without an entry in the rules by hash.
        include_str!("emit/bitcode/pairs.rs"),
        include_str!("emit/bitcode/reuse.rs"),
        include_str!("emit/bitcode/structural.rs"),
        include_str!("emit/bitcode/uniformity.rs"),
        include_str!("emit/by_hash.rs"),
        include_str!("emit/by_hash/rr_raw.rs"),
        include_str!("emit/container.rs"),
        include_str!("emit/counted.rs"),
        include_str!("emit/f16native.rs"),
        include_str!("emit/fp_clean.rs"),
        include_str!("emit/fuse_waterfalls.rs"),
        include_str!("emit/halves.rs"),
        include_str!("emit/host.rs"),
        include_str!("emit/interphigh.rs"),
        include_str!("emit/intersect.rs"),
        include_str!("emit/lane_values.rs"),
        include_str!("emit/lower.rs"),
        include_str!("emit/lower/rr_raw.rs"),
        include_str!("emit/made.rs"),
        include_str!("emit/meshcounts.rs"),
        include_str!("emit/meshexact.rs"),
        include_str!("emit/mod.rs"),
        include_str!("emit/own_bits.rs"),
        include_str!("emit/packed_mask.rs"),
        include_str!("emit/postfx.rs"),
        include_str!("emit/rect.rs"),
        include_str!("emit/rayquery.rs"),
        include_str!("emit/sampler.rs"),
        include_str!("emit/shader.rs"),
        include_str!("emit/shader/nonuniform.rs"),
        include_str!("emit/sites.rs"),
        include_str!("emit/sites/derive.rs"),
        include_str!("emit/sites/local.rs"),
        include_str!("emit/sun_alpha.rs"),
        include_str!("emit/threading.rs"),
        include_str!("emit/turns.rs"),
        include_str!("emit/validator.rs"),
        include_str!("emit/wave.rs"),
        include_str!("gfx10/fields.rs"),
        include_str!("gfx10/mod.rs"),
        include_str!("gfx10/opcodes.rs"),
        include_str!("gfx10/sp3.rs"),
        include_str!("io.rs"),
        include_str!("ir.rs"),
        include_str!("lib.rs"),
        include_str!("native.rs"),
        include_str!("resource.rs"),
        include_str!("spill.rs"),
        include_str!("structure.rs"),
        include_str!("wide_tiles.rs"),
    ]
}

/// The switches the translation of a shader reads (`VICTORY_...`): part of
/// what a kept translation was made with. The screen effect options
/// (`VICTORY_DEPTH_OF_FIELD`, `VICTORY_VIGNETTE`, `VICTORY_DARK_EDGES` and their `F10`
/// rows) are not among them: the translator reads none of them, `victory-gpu`'s
/// `shader_cache` takes them from the settings and keys only the programs they change
/// ([`emit::with_postfx_strips`]). Both caches include the effective
/// [`emit::shader_opt`] mask directly, so `VICTORY_AMD_FAST_FP` changes their
/// keys only through that mask.
pub const SWITCHES: &[&str] = &[
    "VICTORY_ABI_WIDE_LOADS",
    "VICTORY_ADA_FEEDBACK",
    "VICTORY_BATCH_RFL",
    "VICTORY_BINDLESS_WIDE",
    "VICTORY_BLACKWELL_REG_OPT",
    "VICTORY_BOUNDED_LOOPS",
    "VICTORY_BOUNDED_ROOT_BYTES",
    "VICTORY_BUNDLE_TABLE_SRVS",
    "VICTORY_BVH_FENCES",
    "VICTORY_CLASSIFIER_UINT",
    "VICTORY_COHERENT_VIEWS",
    "VICTORY_EARLY_DEPTH_RECOVER",
    "VICTORY_EXACT_TRIG",
    "VICTORY_EXACT_VIEW_ID",
    "VICTORY_EXEC_CLEANUP",
    "VICTORY_EXEC_EDGES",
    "VICTORY_F16_NATIVE",
    "VICTORY_FAST_LIGHTING",
    "VICTORY_FLM3",
    "VICTORY_FLM3_FAST",
    "VICTORY_FOLD_PHI_FORWARDERS",
    "VICTORY_FORWARD_RAW_LANES",
    "VICTORY_FP_CLEAN",
    "VICTORY_FUSE_WATERFALLS",
    "VICTORY_GFX_REG_OPT",
    "VICTORY_HALF_INDEX",
    "VICTORY_HEAP_FIRST_LANE",
    "VICTORY_HEAP_NONUNIFORM",
    "VICTORY_HELPER_AT_ENTRY",
    "VICTORY_INPUT_CASTS",
    "VICTORY_INTERP_HIGH_HALF",
    "VICTORY_JOINED_TABLES",
    "VICTORY_JOIN_EDGES",
    "VICTORY_LANE_DEMAND",
    "VICTORY_LICM_READS",
    "VICTORY_LIGHTING_GATES",
    "VICTORY_LOAD_VECTORIZE",
    "VICTORY_LOCAL_INPUTS",
    "VICTORY_LOCAL_LANE_READS",
    "VICTORY_LOOP_EXIT",
    "VICTORY_LOOP_LIGHTING_GATES",
    "VICTORY_LOOP_REPORT",
    "VICTORY_LOOP_SHAPE",
    "VICTORY_LOOP_SHAPE_DEMOTE",
    "VICTORY_LOOP_SHAPE_OFF",
    "VICTORY_MATERIAL_READS",
    "VICTORY_MESH_EDGE_FLAGS",
    "VICTORY_MESH_EXACT",
    "VICTORY_MESH_FOLD",
    "VICTORY_MESH_FOLD_V2",
    "VICTORY_MESH_GUARD_MERGE",
    "VICTORY_MESH_THREAD_BOUNDS",
    "VICTORY_NATIVE_F16_PACK",
    "VICTORY_NEXTGEN_CODEGEN",
    "VICTORY_NO_LIVE_QUADS",
    "VICTORY_PACKED_SHIFTS",
    "VICTORY_PAIRED_SHADOWS",
    "VICTORY_PINGPONG_EXCHANGE",
    "VICTORY_PIXEL_WAVE_SKIP",
    "VICTORY_PLACE_VALUES",
    "VICTORY_PLAIN_INTS",
    "VICTORY_PROMOTED_CBV_SHIFT",
    "VICTORY_PROMOTE_BINDINGS",
    "VICTORY_PROMOTE_CBVS",
    "VICTORY_PROMOTE_SAMPLERS",
    "VICTORY_PROMOTE_SRVS",
    "VICTORY_PROMOTE_TABLE_SRVS",
    "VICTORY_PROMOTE_TABLE_UAVS",
    "VICTORY_PRUNE_MESH_EXPORTS",
    "VICTORY_RAY_PROCEED_LIMIT",
    "VICTORY_READ_PATHS",
    "VICTORY_REMATERIALIZE",
    "VICTORY_REUSE_DESCRIPTORS",
    "VICTORY_REUSE_RAW_LOADS",
    "VICTORY_ROOT_BUDGET_GUARD",
    "VICTORY_RT_GI_FORCE_OPAQUE",
    "VICTORY_RT_GI_TMAX",
    "VICTORY_RT_REFL_TMAX",
    "VICTORY_RT_SHADOW_DENOISE_FIX",
    "VICTORY_RT_SKIP_PROCEDURAL",
    "VICTORY_SAFE_LANE_SHUFFLE",
    "VICTORY_SCHED_LOADS",
    "VICTORY_SHADER_LOOP_LIMIT",
    "VICTORY_SHADER_OPT",
    "VICTORY_SHADER_SINK_LCA",
    "VICTORY_SHADOW_CS_RELIEF",
    "VICTORY_SHARP_SUN_SHADOWS",
    "VICTORY_SOFTWARE_RT",
    "VICTORY_STAGE_WEIGHTS",
    "VICTORY_STRIP_DEAD_LDS",
    "VICTORY_SUN_ALPHA_RT",
    "VICTORY_UNIFIED_ABI_PLANNER",
    "VICTORY_UNIFORM_FIRST_LANE",
    "VICTORY_UNIFORM_RFL_ELIM",
    "VICTORY_USE_RECOMPUTE",
    "VICTORY_WAVE32_INTRINSICS",
    "VICTORY_WAVE_FAST_SKIP",
    "VICTORY_WAVE_UNIFORM_OPT",
];

/// Keep the paired-code allocator fallback and the three paired shadow routes
/// independently reversible via `VICTORY_PAIRED_SHADOWS=0` (adapted from
/// @frizzynero / nerofrizzy/optimizer v0.1.1).
pub(crate) fn paired_shadows() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        !std::env::var("VICTORY_PAIRED_SHADOWS")
            .is_ok_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off"))
    })
}

#[cfg(test)]
mod sources_completeness_tests {
    use std::path::{Path, PathBuf};

    fn collect_rs(dir: &Path, root: &Path, out: &mut Vec<String>) {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                collect_rs(&path, root, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push(rel);
            }
        }
    }

    #[test]
    fn sources_includes_emit_abi_and_every_non_table_translator_file() {
        let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs(&src_root, &src_root, &mut files);
        let listed = super::sources();
        // Explicitly verify the new promoted-ABI planner is hashed into shader cache keys.
        let abi_src = std::fs::read_to_string(src_root.join("emit/abi.rs")).unwrap();
        assert!(
            listed.iter().any(|&s| s == abi_src),
            "victory_shader::sources() must include emit/abi.rs"
        );
        for rel in files {
            // Excluded per sources() contract: per-hash rule tables and test-only files.
            if rel.starts_with("emit/by_hash/")
                || rel == "emit/sites/table.rs"
                || rel.starts_with("emit/sites/table/")
                || rel.ends_with("_tests.rs")
                || rel.ends_with("/tests.rs")
            {
                continue;
            }
            let content = std::fs::read_to_string(src_root.join(&rel)).unwrap();
            assert!(
                listed.iter().any(|&s| s == content),
                "victory_shader::sources() is missing {rel}"
            );
        }
    }
}
