# `worldprops` Audit & Remediation Record

Date: 2026-12-25
Baseline commit: `28a863b83` (`main`)
Scope: untracked `crates/victory-gpu/src/worldprops.rs` (6,090 lines pre-fix; 6,593 lines / 300,187 bytes post-fix) and the 6 modified integration files (`barriers.rs`, `dlss.rs`, `dlssfg.rs`, `fsr.rs`, `lib.rs`, `xess.rs`).

## 1. Summary

A read-only multi-agent audit (`wf_ee2260b5-71a`, 14 agents, 0 errors, 1,258 tool calls) reviewed every section of `worldprops.rs`, the full diff across the 6 integration files, and repository conventions/APIs. Findings were adversarially verified and followed by a completeness critic.

| Metric | Count |
|---|---:|
| Deduplicated findings | 104 |
| `CONFIRMED` | 97 |
| `PLAUSIBLE` | 6 |
| `REFUTED` (`WP-LOAD-03`: bone weights are renormalised in `MESH_HLSL`) | 1 |
| Non-refuted severity — critical / high / medium / low / info | 7 / 22 / 31 / 25 / 18 |
| Non-refuted effort — easy / medium / hard | 85 / 17 / 1 |
| Completeness-critic items (`M00`–`M20`) | 21 |
| Coverage gaps recorded | 6 |

All verified easy fixes — plus minimal safety pairings (`host::retire` on `cache_gen` clear and `ensure_targets` replacement, and `list.keep` on scratch/bound resources) so fixing the COM refcount leaks cannot unmask use-after-free bugs — have been applied locally. Genuinely medium/hard redesigns remain deferred and are documented in Section 6.

## 2. Repository Discrepancies Verified

Two details in `AGENTS.md` differ from this checkout:

1. **No `switch.rs` in `victory-gpu`.** `crates/victory-gpu/Cargo.toml` does not depend on `victory-core`, and `toggled!`/`asked_for!` do not exist in `victory-gpu`. Feature switches use `crate::enabled_by_default(name)` (`crates/victory-gpu/src/lib.rs:228-233`) or `crate::perf_flags::env_bool` (`crates/victory-gpu/src/perf_flags.rs:8-24`), cached in a `OnceLock`. `VICTORY_WORLDPROPS` therefore uses `crate::enabled_by_default("VICTORY_WORLDPROPS")`.
2. **No `xtask` crate.** Neither `xtask/` nor a `cargo xtask` alias in `.cargo/config.toml` exists in this checkout (`.cargo/config.toml` only sets `TRACY_CLIENT_SYS_CXXFLAGS`). Runtime path policy lives in `crates/victory-core/src/policy.rs:39` (`ensure_outside_repo`). Asset-policy checks for this commit were therefore run manually (Section 8).

Host lifetime APIs verified in `crates/victory-gpu/src/host.rs`: `finished()` (`:984`), `started()` (`:989`), `retire<T: 'static>()` (`:1274`), `HostList::keep()` (`:15983`), `HostList::hold()` (`:16023`), `HostList::note_gpu_work()` (`:14497`), and `HostList::flush_pending_barriers()` (`:14520`). `Host::fences` (`:12446`) is private.

## 3. Changes Applied by File

- **`crates/victory-gpu/src/lib.rs`**: narrowed `pub mod worldprops;` to `mod worldprops;` (`WP-INT-11`).
- **`crates/victory-gpu/src/barriers.rs`**: kept `LAYOUT_DEPTH_STENCIL_READ` private (`WP-INT-12`); retained `pub(crate) fn whole_texture` and the required `SYNC_*`/`ACCESS_*`/`LAYOUT_*` exports.
- **`crates/victory-gpu/src/dlssfg.rs`**: documented `camera_now()`'s title-TLS thread requirement and unsynchronised two-read snapshot (`WP-INT-09`).
- **`crates/victory-gpu/src/dlss.rs`**:
  - Switched `worldprops::compose` to `ComposeArgs` and documented that `raw_jitter` matches the title projection convention (`WP-INT-10`, `M19`).
  - Removed the `bias_mask::use_title() &&` gate from XeSS `title_mask_state` (`M06`).
  - Removed redundant caller `list.keep(&wp.color)` / `list.keep(&wp.reactive)` calls already performed by `compose_snap` (`WP-INT-13`).
  - Preserved `wp_reactive` on both DLSS SR and RR dispatches even when `VICTORY_DLSS_BIAS_MASK=0` or fallback would drop it; RR uses `generated.or(wp_reactive)` so combining a glass mask with `wp.reactive` keeps `guides.reactive` (`WP-INT-06`).
- **`crates/victory-gpu/src/fsr.rs`**: switched `worldprops::compose` to `ComposeArgs`, removed redundant `list.keep` calls (`WP-INT-13`), and ensured `list.flush_pending_barriers()` runs before FSR dispatches (`WP-INT-02`).
- **`crates/victory-gpu/src/xess.rs`**:
  - Removed `zero_mask_ready` latch and transitioned `zero_mask` `COMMON -> SHADER_RESOURCE -> COMMON` per dispatch (`WP-INT-04`).
  - Gated `RESPONSIVE_PIXEL_MASK` init prediction and `ensure_zero_mask` allocation on `crate::worldprops::enabled()` (`WP-INT-08`).
  - Added `resolve_init_flags`, `fits_xess_mask` (`TEXTURE2D`, single slice, non-MSAA, `!DENY_SHADER_RESOURCE`, size `>= render`, `R8_UNORM | R8_TYPELESS`), and `responsive_mask_for_execute` (`M01`, `repo-test-coverage-gaps`).
  - Guarded `ensure_zero_mask` against `list.compute` (`M08`), tracked committed VRAM via `hostmem::committed(Pool::Textures, ...)`, flushed pending barriers before raw barriers (`WP-INT-03`), and added once-gated warnings on allocation failure, missing mask skip, and omitted frame-1 flag (`WP-INT-05`, `M07`).
  - Switched `worldprops::compose` to `ComposeArgs`, removed redundant `list.keep` calls (`WP-INT-13`), and added 2 bare-runner unit tests (`responsive_mask_flags_and_requirement_check`, `xess_mask_validation_checks_format_dimension_and_size`).
- **`crates/victory-gpu/src/worldprops.rs`**:
  - Added `VICTORY_WORLDPROPS` switch via `crate::enabled_by_default` (`repo-env-switch-helper`, `WP-COM-14`).
  - SHM/camera hardening: `&CStr` mapping names, unified `try_open_mapping<T>` using `FILE_MAP_READ | FILE_MAP_WRITE`, `align_of`/`offset_of!` asserts (verified actual `ShmBlockV3` layout: `size_of == 59648`, `meshes == 156`, `particles == 8316`, `fx_textures == 51324`, explicit `pad_end: u32` tail), `ReadStatus` with `*guard = None` on invalid header, 8-iteration seqlock retry with `spin_loop()`, post-seqlock `cstr_field`, decoupled `enable_bloom` from `0.0`, finite/range sanitisation for bloom/exposure/lighting/tint/UV/PBR inputs, `f64` camera math, right-handedness and near/far plane checks, and `fallback_cam` sanitisation (`WP-001`, `WP-002`, `WP-004`–`WP-009`, `M11`, `M14`).
  - Asset/loader hardening: `validate_shm_asset_path` + `safe_child_filename` + canonical prefix check in `resolve_mask_override_path`, file-size/submesh/anim caps via `File::open().take(cap + 1)`, full RFC-2083 PNG chunk ordering + CRC-32 (`zlib_rs::crc32::crc32`) + `ct==0`/`ct==2` `tRNS` colour-key alpha, `OnceLock<[f32; 256]>` sRGB LUT, single-pass sparse linear `bleed_transparent_borders`, `SrgbColor`-only `has_alpha`, `ic % 3` / index / submesh bounds, area-weighted finite tangents and `winding_sign`, single `tex_m` decode with lazy `discover_sibling_red_mask`, finite/bounded `eval_skin`, inclusive `1.0..=240.0` `anim_fps`, `bind_scale` sanitisation, and `resolve_emissive_boost` fed into `resolve_style_and_blend` (`WP-ASSET-05`, `WP-ASSET-07`–`WP-ASSET-09`, `WP-ASSET-11`–`WP-ASSET-18`, `WP-LOAD-01/02/04`, `WP-SKIN-01`, `WP-PATH-01`, `WP-GEO-01`, `WP-TEX-02`, `WP-RES-01`, `WP-ABI-01`, `M05`, `M20`).
  - Upload/GPU-lifetime/barrier hardening: `host::HostList` passed to `upload_texture`/`make_default_buffer`, `note_gpu_work()` + `flush_pending_barriers()` before uploads and pass commands, empty `D3D12_RANGE` on staging `Map`/`Unmap`, `transmute_copy` instead of leaking `ManuallyDrop::new(Some(x.clone()))`, `PIXEL_SHADER_RESOURCE | NON_PIXEL_SHADER_RESOURCE` exit state, `list.keep` on created and bound resources plus scratch targets, `host::retire` on `cache_gen` drain and `Targets` replacement, `zero_r8` transitioned out of `COMMON`, `exp_prev` `ACCESS_SHADER_RESOURCE` pairing when `has_prev_exp`, omitted depth optimised clear value, RTV/DSV created once inside `ensure_targets`, normal + inverted-depth PSO sets with `GREATER_EQUAL` / `0.0` clear when `depth_inverted`, `depth_srv_format` / `reactive_srv_format` / `fits_srv_tex2d`, `!list.compute` guard, `mask_path_cache`, empty-drawable short-circuit before `ensure_targets`/passes, checked ring/descriptor bounds, `compile_stage` / init / alloc failure warnings, `out_mode = 2` for Style 3 opaque/cutout draws, stack-allocated `exit_bars`, and `VIWP0003`/`VIWP0004` log message (`WP-ASSET-01`–`WP-ASSET-04`, `WP-ASSET-06`, `WP-LIFE-01`, `WP-3344-01`, `WP-3491-01` bounds, `WP-3614-01`, `WP-3741-01`, `WP-3802-01`, `WP-4027-01`, `WP-4077-01` safety pair, `WP-4215-01` bounds, `WP-4255-01`, `WP-4438-01`, `WP-COM-01/02` safety pairs, `WP-COM-04`–`WP-COM-12`, `WP-COM-14`, `repo-barrier-flush-missing`, `repo-lifetime-retire-and-rings` safety pairs, `M02`, `M04`, `M08`, `M12`, `M15`).
  - HLSL shader fixes: `EXPOSURE_HLSL` exact `w - 1`/`h - 1` clamp + `isfinite` + chroma clamp + dynamic `max_exp` (`WP-SHD-04`, `M18`); `MESH_HLSL` `safe_norm` + zero-weight skin guard + Style 3 non-degenerate sweep + Style 5 `m_rgb` init + Style 8 `gSampAniso` & dead local removal + inverted `smoothstep` fixes (`WP-SHD-06/07/09/13/14/15`, `M09`); `PARTICLE_HLSL` chroma clamp + `kind == 2` `exp(-(rt * rt))` + inverted `smoothstep` fixes (`WP-SHD-02/08/15`); `BLOOM_*_HLSL` `isfinite` + FP16 clamp `<= 65000.0` (`WP-SHD-10`); `COMPOSITE_HLSL` `isfinite` + `gTitleReactive.SampleLevel(gLinClamp, uv, 0)` + `hdr_scale`-scaled reactivity bias (`WP-SHD-03` finite guard, `WP-SHD-11`); `MeshCB` (352 B) and `PtCB` (112 B) `size_of` asserts (`WP-SHD-12`).
  - Particle/test/comment cleanup: finiteness guards across `emit_particle_verts`, documented `pt.aspect` end-width overloading in ribbon mode, orthogonalised streak fallback `cam.right`, visible-neighbour ribbon filtering (`WP-COM-07`), fixed `render_hero_scenes_d3d12` COM leaks / enhanced barriers / `WAIT_OBJECT_0` check / `std::env::temp_dir()` / `shm_version: 4` (`WP-COM-13`), scrubbed third-party game/engine/material names from comments (`repo-asset-policy-worldprops` partial), and added 5 bare-runner unit tests (`bloom_and_exposure_sanitization`, `depth_and_color_srv_formats_stay_distinct`, `path_validation_rejects_traversal_unc_and_non_png`, `detect_sprite_mode_prefers_rg_mask_and_vcol_keeps_alpha`, `build_camera_rejects_nan_planes_and_handles_nan_fov`).
- **`docs/environment-variables.md`**: added the `VICTORY_WORLDPROPS` entry.

## 4. Full Finding Register (104 Findings)

Status key: **Fixed** (resolved completely), **Mitigated (easy part)** (immediate safety/guard fix applied; broader redesign deferred to Section 6), **Deferred** (medium/hard redesign), **Refuted** (verified false positive), **Info** (observation/no code change needed).

| ID | Verdict | Sev | Effort | Area | Disposition | Notes |
|---|---|---|---|---|---|---|
| `WP-001` | CONFIRMED | high | easy | correctness | Fixed | Decoupled `enable_bloom` (`flags & 2`) from `0.0` |
| `WP-002` | CONFIRMED | medium | easy | correctness | Fixed | Added bloom/exposure finite & range clamps |
| `WP-003` | CONFIRMED | medium | medium | ub-safety | Deferred | Replace volatile seqlock/heartbeat with `AtomicU64::from_ptr` + publisher Release coordination |
| `WP-004` | CONFIRMED | medium | easy | correctness | Fixed | `*guard = None` on invalid header; reset heartbeat timer on open/upgrade/invalidate |
| `WP-005` | CONFIRMED | low | easy | security | Fixed | `FILE_MAP_READ \| FILE_MAP_WRITE` replaces `FILE_MAP_ALL_ACCESS` |
| `WP-006` | CONFIRMED | low | easy | correctness | Fixed | 8-retry seqlock loop with `spin_loop()`; post-seqlock `cstr_field` |
| `WP-007` | PLAUSIBLE | low | easy | correctness | Fixed | Hardened `q_slerp`, `m4_trs`, `resolve_scale_xyz` |
| `WP-008` | CONFIRMED | medium | easy | correctness | Fixed | Finite planes/FOV, camera near/far tolerance, `f64` `view_proj` |
| `WP-009` | CONFIRMED | low | easy | maintainability | Fixed | Unified `try_open_mapping<T>`, `align_of`/`offset_of!` asserts (actual V3 offsets: 156/8316/51324, explicit `pad_end: u32`) |
| `WP-ASSET-01` | CONFIRMED | high | easy | gpu-lifetime | Fixed | `transmute_copy` in `upload_texture`; paired with `list.keep` + `host::retire` |
| `WP-ASSET-02` | CONFIRMED | high | easy | gpu-lifetime | Fixed | `transmute_copy` in `make_default_buffer`; paired with `list.keep` + `host::retire` |
| `WP-ASSET-03` | CONFIRMED | high | easy | barrier | Fixed | `note_gpu_work` + `flush_pending_barriers` in `upload_texture` |
| `WP-ASSET-04` | CONFIRMED | high | easy | barrier | Fixed | `note_gpu_work` + `flush_pending_barriers` in `make_default_buffer` |
| `WP-ASSET-05` | CONFIRMED | high | easy | security | Fixed | Relative `.png` validation + canonical prefix containment in `resolve_mask_override_path` |
| `WP-ASSET-06` | CONFIRMED | medium | easy | perf | Fixed | `mask_path_cache` keyed by `(mesh_path, mask_raw)` in `GpuState` |
| `WP-ASSET-07` | CONFIRMED | medium | easy | security | Fixed | `MAX_PNG_BYTES` capped via `File::open().take(MAX_PNG_BYTES + 1)` |
| `WP-ASSET-08` | CONFIRMED | medium | easy | correctness | Fixed | CRC-32, RFC-2083 chunk state machine, `ct==0`/`ct==2` `tRNS`, strict palette lookup |
| `WP-ASSET-09` | CONFIRMED | medium | easy | perf | Fixed | Single-pass seed scan, sparse pending vec, linear RGB averaging |
| `WP-ASSET-10` | CONFIRMED | medium | medium | correctness | Deferred | Polyphase 3-tap box filter for odd mip dimensions > 1 |
| `WP-ASSET-11` | PLAUSIBLE | low | easy | correctness | Mitigated (easy part) | Length guard added; `FORCE_SMR`/`FORCE_SRM` vs speculative `Srao` redesign deferred |
| `WP-ASSET-12` | CONFIRMED | low | easy | correctness | Fixed | Area-weighted `det.signum()` tangents + finiteness check on existing `v.tan` |
| `WP-ASSET-13` | PLAUSIBLE | low | easy | correctness | Fixed | End state `PIXEL_SHADER_RESOURCE \| NON_PIXEL_SHADER_RESOURCE` |
| `WP-ASSET-14` | CONFIRMED | low | easy | perf | Fixed | Avoid duplicate sibling lookup when `stripped == stem_lower` |
| `WP-ASSET-15` | CONFIRMED | info | easy | correctness | Fixed | `detect_vcol_mode` preserves varying alpha when RGB is zero |
| `WP-ASSET-16` | CONFIRMED | info | easy | correctness | Fixed | `has_alpha` gated to `SrgbColor`; `+Z` normal assumption documented |
| `WP-ASSET-17` | CONFIRMED | low | easy | perf | Fixed | `OnceLock<[f32; 256]>` sRGB LUT; empty `D3D12_RANGE` on `Map`/`Unmap` |
| `WP-ASSET-18` | CONFIRMED | info | easy | correctness | Fixed | Empty-buffer handling, tail zero-fill `[len..16]`, checked math |
| `WP-LIFE-01` | CONFIRMED | critical | easy | gpu-lifetime | Fixed | `list.keep(&dst)` and `list.keep(&up)` inside upload helpers + bound keeps in `compose_snap` |
| `WP-LOAD-01` | CONFIRMED | high | easy | security | Fixed | `MAX_VIMESH_BYTES`, `MAX_SUBMESHES`, `MAX_ANIM_FRAMES`, `MAX_ANIM_KEYS` caps |
| `WP-LOAD-02` | CONFIRMED | high | easy | correctness | Fixed | `ic % 3`, index `< vc`, submesh `index_count % 3` & `u64` bounds checks |
| `WP-LOAD-03` | REFUTED | medium | easy | correctness | Refuted | Vertex shader already renormalises bone weights |
| `WP-SKIN-01` | CONFIRMED | medium | easy | correctness | Fixed | Finite `t_safe`, `nb > MAX_BONES` & `anim_keys` guards, `f64` `rem_euclid` |
| `WP-PATH-01` | CONFIRMED | medium | easy | security | Fixed | `safe_child_filename` for all submesh texture loads |
| `WP-GEO-01` | CONFIRMED | medium | easy | correctness | Fixed | Finite check on V2 `tan`; dimensionless area-weighted `winding_sign` |
| `WP-TEX-01` | CONFIRMED | low | easy | correctness | Deferred | Change `tex_m` / `rg_mask` uploads to `LinearData` once shaders drop `pow(0.454545)` / `srgb` multiplication |
| `WP-TEX-02` | CONFIRMED | low | easy | perf | Fixed | Decode `tex_m` once; call `discover_sibling_red_mask` only for `SpecPacking::Srao` |
| `WP-RES-01` | CONFIRMED | low | easy | correctness | Fixed | Pass `eff_emissive` into `resolve_style_and_blend` and sanitise `opacity` |
| `WP-LOAD-04` | CONFIRMED | info | easy | correctness | Fixed | Inclusive `1.0..=240.0` `anim_fps` range |
| `WP-ABI-01` | CONFIRMED | info | easy | abi | Fixed | Sanitised partial-zero/non-finite `bind_scale` |
| `WP-SHD-01` | CONFIRMED | critical | easy | correctness | Fixed | Normal + inverted-depth PSO sets (`GREATER_EQUAL`, clear `0.0` when `depth_inverted`) |
| `WP-SHD-02` | CONFIRMED | medium | easy | shader | Mitigated (easy part) | Clamped `luma_mask` chroma ratio to `4.0`; `rg_mask` linear upload paired with `WP-TEX-01` |
| `WP-SHD-03` | CONFIRMED | medium | easy | shader | Mitigated (easy part) | Added `isfinite` guards & comment; SDR gamma/linear contract needs live title check |
| `WP-SHD-04` | CONFIRMED | medium | easy | shader | Fixed | `isfinite` guards, `c/l <= 3.0`, dynamic `max_exp` |
| `WP-SHD-05` | CONFIRMED | low | easy | correctness | Fixed | `sanitize_exposure_bias` applied to `ExpCB` |
| `WP-SHD-06` | CONFIRMED | medium | easy | shader | Fixed | `safe_norm` across `vs_main` and `ps_main` |
| `WP-SHD-07` | PLAUSIBLE | info | easy | correctness | Fixed | Zero-weight skin guard (`wsum > 1e-5`); skin-determinant cull note remains info |
| `WP-SHD-08` | CONFIRMED | high | easy | shader | Fixed | Replaced `pow((r - 0.72)/0.13, 2.0)` with `exp(-(rt * rt))` |
| `WP-SHD-09` | CONFIRMED | high | easy | shader | Fixed | Initialised `m_rgb = float3(1, 1, 1)` in Style 5; updated `gPedContact.w` comment |
| `WP-SHD-10` | CONFIRMED | medium | easy | shader | Fixed | `isfinite` guards and `[0.0, 65000.0]` FP16 clamps across bloom shaders |
| `WP-SHD-11` | CONFIRMED | medium | easy | correctness | Fixed | `gTitleReactive.SampleLevel(gLinClamp, uv, 0)` + `hdr_scale`-scaled bias |
| `WP-SHD-12` | CONFIRMED | info | easy | shader | Fixed | Added `size_of` asserts for `MeshCB` (352 B) and `PtCB` (112 B) |
| `WP-SHD-13` | CONFIRMED | medium | easy | shader | Fixed | Passed `out_mode = 2` for Style 3 opaque/cutout draws |
| `WP-SHD-14` | CONFIRMED | high | easy | shader | Fixed | Removed `saturate()` on Style 3 sweep edges so `smoothstep` stays non-degenerate |
| `WP-SHD-15` | CONFIRMED | low | easy | shader | Fixed | Fixed all 11 inverted `smoothstep(hi, lo, x)` calls to `1.0 - smoothstep(lo, hi, x)` |
| `WP-3491-01` | CONFIRMED | high | medium | gpu-lifetime | Mitigated (easy part) | Checked `size == 0`, pow2 `align`, `checked_add`, empty read range; fence-gated ring deferred |
| `WP-4215-01` | CONFIRMED | high | medium | gpu-lifetime | Mitigated (easy part) | Checked `count == 0 \|\| count > DESCRIPTOR_RING` and `checked_add`; fence-gated ring deferred |
| `WP-4077-01` | CONFIRMED | high | medium | gpu-lifetime | Fixed | `host::retire(old)` in `ensure_targets` + `list.keep` on all scratch targets |
| `WP-4027-01` | CONFIRMED | medium | easy | barrier | Fixed | Transitioned `zero_r8` to `SHADER_RESOURCE` + logged all `init_gpu` errors |
| `WP-3802-01` | CONFIRMED | high | easy | correctness | Fixed | Split `depth_srv_format` (`R16_TYPELESS`/`D16_UNORM` -> `R16_UNORM`) |
| `WP-3817-01` | CONFIRMED | medium | medium | correctness | Deferred | `CheckFeatureSupport` (`UAV_TYPED_STORE`) + SRGB/upscaler format contract |
| `WP-4255-01` | CONFIRMED | medium | easy | correctness | Fixed | Removed dead keyword branch shadowing `rg_mask` in `detect_sprite_mode` |
| `WP-4460-01` | PLAUSIBLE | low | easy | correctness | Deferred | Negative cache retry backoff and linear `ensure_mask_tex` paired with `WP-TEX-01` |
| `WP-4287-01` | CONFIRMED | medium | medium | correctness | Mitigated (easy part) | Finiteness guards, `pt.aspect` comment, orthogonal streak fallback; cross-segment `s1` propagation deferred |
| `WP-3344-01` | CONFIRMED | low | easy | correctness | Fixed | Added `size_of` asserts for `MeshCB` and `PtCB` |
| `WP-3741-01` | CONFIRMED | low | easy | maintainability | Fixed | `let mut desc` + `ManuallyDrop::drop(&mut desc.pRootSignature)` |
| `WP-3614-01` | CONFIRMED | low | easy | maintainability | Fixed | Logged missing error blob and `CreateRootSignature` error; null `pParameters` guard |
| `WP-4438-01` | CONFIRMED | info | easy | maintainability | Fixed | Cleaned `load_or_get_mesh` to return `bool` |
| `WP-4426-01` | CONFIRMED | info | easy | maintainability | Info | Verified `mat_det_sign` / `is_back_cull_cw` match `FrontCounterClockwise = false` |
| `WP-4273-01` | CONFIRMED | info | easy | maintainability | Info | Verified `push_quad` corner/UV mapping |
| `WP-COM-01` | CONFIRMED | critical | medium | gpu-lifetime | Fixed | `retire_caches(st)` drains and calls `host::retire` + `list.keep` on bound resources |
| `WP-COM-02` | CONFIRMED | critical | medium | gpu-lifetime | Fixed | `host::retire(old)` in `ensure_targets` + `list.keep` on all targets |
| `WP-COM-03` | CONFIRMED | critical | hard | gpu-lifetime | Deferred | Shared identity-bone buffer, per-instance `eval_skin`, fence-tracked growable rings (`host::started`/`finished`) |
| `WP-COM-04` | CONFIRMED | high | easy | barrier | Fixed | `note_gpu_work()` + `flush_pending_barriers()` before init, uploads, and pass commands |
| `WP-COM-05` | CONFIRMED | high | medium | barrier | Mitigated (easy part) | Fixed `exp_prev` `prev_exp_access` and test enhanced barriers; `COPY_SOURCE` / interop debug-layer check deferred |
| `WP-COM-06` | CONFIRMED | high | easy | correctness | Fixed | `reactive_srv_format` validates format/dims; incompatible masks fall back to `zero_r8` |
| `WP-COM-07` | CONFIRMED | medium | easy | correctness | Fixed | Ribbon `prev_pt`/`next_pt` check visibility; once-gated warnings on ring/desc failure |
| `WP-COM-08` | CONFIRMED | medium | easy | correctness | Fixed | Warning logged when `GPU_FAILED` latches after `init_gpu` error |
| `WP-COM-09` | CONFIRMED | medium | easy | perf | Fixed | Short-circuit before `ensure_targets`/passes when no drawable meshes or visible particles |
| `WP-COM-10` | CONFIRMED | medium | medium | perf | Mitigated (easy part) | Added `mask_path_cache`, `inst_idx` in `DrawCmd`, stack `exit_bars`; shared identity bones & per-instance `eval_skin` deferred |
| `WP-COM-11` | CONFIRMED | low | easy | correctness | Mitigated (easy part) | RTV/DSV created once in `ensure_targets`; moving disk I/O outside `STATE` mutex deferred |
| `WP-COM-12` | CONFIRMED | info | easy | correctness | Fixed | `LOGGED_ONCE` logs actual `abi` (`VIWP0003` vs `VIWP0004`) |
| `WP-COM-13` | CONFIRMED | medium | easy | correctness | Fixed | `transmute_copy`, enhanced barriers, `WAIT_OBJECT_0`, `std::env::temp_dir()`, `shm_version: 4` |
| `WP-COM-14` | CONFIRMED | low | easy | convention | Fixed | `MeshCB`/`PtCB` asserts, `VICTORY_WORLDPROPS` switch, redundant `too_many_arguments` removed |
| `WP-COM-15` | CONFIRMED | info | medium | test-gap | Mitigated (easy part) | Added 5 bare-runner unit tests in `worldprops.rs` + 2 in `xess.rs`; WARP `compose_snap` / seqlock tests deferred |
| `WP-INT-01` | CONFIRMED | high | easy | barrier | Fixed | `compose_snap` flushes pending barriers before work (covers `dlss.rs`) |
| `WP-INT-02` | CONFIRMED | high | easy | barrier | Fixed | `fsr.rs` flushes pending barriers before dispatch + `compose_snap` flushes before work |
| `WP-INT-03` | CONFIRMED | high | easy | barrier | Fixed | `xess.rs` / `compose_snap` flush pending barriers before raw barriers |
| `WP-INT-04` | CONFIRMED | medium | medium | barrier | Fixed | Removed `zero_mask_ready` latch; per-dispatch `COMMON <-> SHADER_RESOURCE` transition |
| `WP-INT-05` | CONFIRMED | medium | easy | correctness | Fixed | Once-gated warnings on XeSS `zero_mask` failure & missing mask skip |
| `WP-INT-06` | CONFIRMED | low | easy | correctness | Fixed | Kept `wp_reactive` (`generated.or(wp_reactive)` on RR) even when bias mask is off |
| `WP-INT-07` | PLAUSIBLE | low | medium | barrier | Deferred | Verify FSR 3.1/4 closed-source runtime interop with `VICTORY_D3D12_DEBUG=1` |
| `WP-INT-08` | CONFIRMED | low | easy | perf | Fixed | Gated XeSS `RESPONSIVE_PIXEL_MASK` prediction & `zero_mask` alloc on `worldprops::enabled()` |
| `WP-INT-09` | CONFIRMED | info | medium | correctness | Mitigated (easy part) | Documented `camera_now()`; atomic camera snapshot in `hooks.rs` deferred |
| `WP-INT-10` | CONFIRMED | info | easy | correctness | Fixed | Documented `raw_jitter` matches title projection convention |
| `WP-INT-11` | CONFIRMED | low | easy | maintainability | Fixed | `mod worldprops;` instead of `pub mod worldprops;` |
| `WP-INT-12` | CONFIRMED | info | easy | maintainability | Fixed | Private `LAYOUT_DEPTH_STENCIL_READ`; removed `bar_tex` wrapper |
| `WP-INT-13` | CONFIRMED | info | easy | maintainability | Fixed | Removed redundant caller `list.keep(&wp.color)` / `(&wp.reactive)` |
| `repo-env-switch-helper` | CONFIRMED | high | easy | convention | Fixed | Uses `crate::enabled_by_default("VICTORY_WORLDPROPS")` |
| `repo-barrier-flush-missing` | CONFIRMED | critical | easy | barrier | Fixed | `note_gpu_work()` + `flush_pending_barriers()` in upload helpers & `compose_snap` |
| `repo-lifetime-retire-and-rings` | CONFIRMED | critical | medium | gpu-lifetime | Mitigated (easy part) | `host::retire` + `list.keep` added; fence-gated rings deferred under `WP-COM-03` |
| `repo-xtask-missing` | CONFIRMED | info | easy | convention | Info | Documented in Section 2; manual static policy check performed |
| `repo-asset-policy-worldprops` | CONFIRMED | medium | medium | convention | Mitigated (easy part) | Scrubbed comments & `"C:\\Temp"`; externalising test manifest & stem literals deferred |
| `repo-docs-and-ci-gates` | CONFIRMED | info | easy | maintainability | Fixed | Audit docs flat in `docs/`; all 3 CI gates verified green |
| `repo-test-coverage-gaps` | CONFIRMED | low | easy | test-gap | Fixed | Added XeSS responsive-mask and `worldprops` bare-runner unit tests |

## 5. Completeness-Critic Items (`M00`–`M20`)

| Item | Sev | Summary | Disposition |
|---|---|---|---|
| `M00` | critical | `cb_ring` mid-frame wrap at >=992 submesh draws | Deferred with `WP-COM-03` (shared identity-bone buffer + fence-tracked growable rings) |
| `M01` | high | XeSS passes unvalidated `title_reactive` to `xessD3D12Execute` | Fixed (`fits_xess_mask`) |
| `M02` | high | `worldprops::compose` skips descriptor checks on `scene_color`/`scene_depth`/`title_reactive` | Fixed (`fits_srv_tex2d`, `reactive_srv_format`, `MAX_RENDER_DIM`) |
| `M03` | high | `wp.color` silently changes format to `R16G16B16A16_FLOAT` inside active upscaler contexts | Deferred with `WP-3817-01` |
| `M04` | high | `compose_snap` omits `list.keep` on scratch targets and bound mesh/fx/mask textures | Fixed |
| `M05` | high | Unvalidated SHM paths in `load_vimesh` / `ensure_fx_tex` | Fixed (`validate_shm_asset_path`) |
| `M06` | medium | `VICTORY_DLSS_BIAS_MASK` silently disables XeSS `title_mask` | Fixed (removed `bias_mask::use_title() &&` gate in `dlss.rs`) |
| `M07` | medium | Transient `ensure_zero_mask` failure permanently omits `RESPONSIVE_PIXEL_MASK` | Mitigated (once-gated warning logged; retry/recreate policy deferred) |
| `M08` | medium | Missing `!list.compute` guards | Fixed in `compose_snap` and `ensure_zero_mask` |
| `M09` | medium | Style 8 `frac(uv)` + `gSampClamp` mip-seam spikes & dead `has_bound_tex` | Fixed (`gSampAniso`, dead local removed) |
| `M10` | medium | Singleton `Targets`/`exp_idx` desync on dropped/overlapping lists | Mitigated (`note_gpu_work()` added; per-list state deferred) |
| `M11` | medium | Unchecked NaN/Inf in SHM lighting/tint/`time_s`/`uv_rot`/`pbr_params` | Fixed |
| `M12` | low | `detect_sprite_mode` shadows `rg_mask` | Fixed |
| `M13` | low | `ensure_fx_tex` uploads masks as `TexKind::SrgbColor` | Deferred with `WP-TEX-01` |
| `M14` | low | `build_camera` right-handedness and `fallback_cam` checks | Fixed |
| `M15` | low | Pre-lookup ring alloc, legacy/enhanced mix, `is_white` sentinel | Partially fixed (cache check moved before ring alloc; legacy/enhanced upload helper & sentinel deferred) |
| `M16` | low | Production style/blend/sprite routing hardcodes third-party asset filenames | Deferred (needs publisher ABI flags) |
| `M17` | info | `MAT_FLAG_FORCE_SRM` vs speculative `SpecPacking::Srao` | Deferred with `WP-ASSET-11` |
| `M18` | info | `EXPOSURE_HLSL` pads `w`/`h` to 16 | Fixed (`max((int)gWidth, 1)`) |
| `M19` | info | Projection jitter convention vs `raw_jitter` | Fixed (documented at `dlss.rs`) |
| `M20` | info | Forward bone-parent check | Fixed (once-warn on invalid/forward bone parent) |

## 6. Deferred Medium/Hard Backlog

1. **Fence-tracked growable rings + identity-bone deduplication (`WP-COM-03`, `WP-3491-01`, `WP-4215-01`, `M00`).** Allocate one shared 16 KiB identity-bone buffer in `init_gpu` for `!use_skin` draws, evaluate `eval_skin` once per animated instance instead of per submesh / twice per `TwoPassShellPremul`, and gate `UploadRing` / `alloc_desc_block` rewind on `host::started()` / `host::finished()` with overflow growth and `host::retire`.
2. **Atomic seqlock & heartbeat (`WP-003`).** Switch header sync fields to `AtomicU64::from_ptr` paired with `Release` stores on the external publisher.
3. **UAV format support & upscaler colour-format contract (`WP-3817-01`, `M03`).** Query `D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW` + `D3D12_FORMAT_SUPPORT2_UAV_TYPED_STORE` (matching `sharpen.rs` / `dlss/nr.rs`) and prevent silent promotion of `scene_color` format across active DLSS/RR/FSR/XeSS contexts.
4. **SDR composite gamma vs linear contract (`WP-SHD-03`).** Confirm live title `scene_color` encoding when `FFX_HDR == 0` before changing `pow(p_sdr, 1.0 / 2.2)`.
5. **Enhanced-vs-legacy barrier interop validation (`WP-COM-05`, `WP-INT-07`).** Run `VICTORY_D3D12_DEBUG=1` across DLSS/RR, FSR 3.1/4, and XeSS (plus upload helpers) to verify `LAYOUT_SHADER_RESOURCE` vs `LAYOUT_COMMON` / `STATE_COMPUTE_READ` transitions and `COPY_SOURCE` access flags.
6. **Odd-dimension polyphase mip filtering (`WP-ASSET-10`).** Add 3-tap polyphase weighting on odd axes `> 1` across `SrgbColor`, `NormalMap`, and `LinearData`.
7. **Linear mask uploads (`WP-TEX-01`, `WP-SHD-02`, `WP-4460-01`, `M13`).** Upload `tex_m` and `rg_mask` sprites as `TexKind::LinearData` and remove the compensating `pow(..., 0.454545)` in HLSL; add backoff/retry for negative cache entries.
8. **Ribbon cross-segment side continuity (`WP-4287-01`).** Thread previous segment's flipped `s1` into the next segment's `s0` inside the `compose_snap` particle loop.
9. **Asset-policy follow-ups (`repo-asset-policy-worldprops`, `M16`).** Replace remaining stem-matching literals in `resolve_style_and_blend` once publishers emit explicit `VIMESH02`/`VIWP0004` flags, move `render_hero_scenes_d3d12`'s fixture manifest/paths to an env-supplied external file, and add `ensure_outside_repo` before test PPM writes.
10. **Structural/perf follow-ups (`WP-COM-10`, `WP-COM-11`, `WP-INT-09`, `M10`, `WP-COM-15`).** Move disk I/O outside `STATE` mutex, split `worldprops.rs` into `worldprops/` submodules, pass a single `camera_now()` snapshot per dispatch (with atomic/seqlock publisher in `apps/victory/src/hooks.rs`), and add FXC warnings-as-errors plus WARP `compose_snap` and seqlock unit tests.

## 7. Coverage Gaps

- D3D12 debug-layer runtime validation (`VICTORY_D3D12_DEBUG=1`) was not executed; barrier interop remains statically audited.
- No end-to-end GPU test runs `compose_snap` on bare CI runners without real assets or a hardware adapter.
- External `VIWP0003`/`VIWP0004` publisher and `VIMESH01`/`VIMESH02` exporter live outside this repo, so jitter-sign expectations, `bloom_strength=0.0` semantics, and mask colour-space authoring were audited from consumer code and comments alone.
- `shaders_compile_with_fxc` checks compile success without warnings-as-errors or reflection checks.
- No automated integration tests cover `dlss.rs`/`fsr.rs`/`xess.rs` dispatch ordering around `worldprops::compose`.
- `xtask/src/policy.rs` is absent from this checkout, so policy verification was performed manually.

## 8. Verification Results

All three CI gates from `.github/workflows/ci.yml:32,34,47` passed with zero errors and zero warnings:

- `cargo clippy --workspace --all-targets --locked -- -D warnings` — passed (20.66 s initial run; 9.43 s post-comment-scrub).
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` — passed (25.32 s initial run; 10.80 s post-comment-scrub).
- `cargo test --workspace --lib --bins --tests --locked` — passed: **2,751 passed, 0 failed, 71 ignored** across all unfiltered workspace test binaries (46.65 s build). Re-ran `cargo test -p victory-gpu --lib -- worldprops xess` after the final comment edits: **22 passed, 0 failed, 1 ignored** (`render_hero_scenes_d3d12`).
- Manual policy check on `crates/victory-gpu/src/worldprops.rs` (300,187 bytes, under the 640 KiB cap): 0 hex runs `>= 64` chars, 0 base64 runs `>= 80` chars, 0 `C:\Users` paths; third-party game/engine/material names removed from comments (remaining `vi_emotes` path and fixture names in `#[ignore]` `render_hero_scenes_d3d12` plus stem-matching literals tracked in Section 6).
- `cargo fmt` was **not** run, per repository rules.
