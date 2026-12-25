# Cross-Repository Performance, Shader, Quality & Stability Harvest

## Overview

This document records the architecture audit, implementation wave, and adversarial verification pass across all five engine subsystems (`victory-shader`, `shaders/replace`, `victory-gpu`, `victory-hle` + `victory-loader`, and `apps/victory`).

A 10-agent discovery and verification pipeline audited **103 candidate improvements** across external reference forks, filtering out items already implemented in `VIctory-MA` (`WaitOnAddress` fence waits, `libopus 1.5.2`, `fast-bcpack 0.2.0` SIMD decode, RDNA4 enhanced barrier sanitization, `0x0FFFFFFF` DXR instance flags mask, DLSS-NR motion capture) and Linux/Vulkan-only driver items. From the actionable set, **38 improvements** were implemented across 54 files, followed by a 5-agent adversarial code-review pass that surfaced and resolved **21 findings** before final CI verification.

All code adheres strictly to `docs/asset-policy.md` Rule #1: zero game assets, zero verbatim game function dumps (`> 32 B` verified via runtime BLAKE3 digests over mapped memory), zero binary/hex blobs, and pure LF line endings.

---

## Track 1 — `victory-shader` (GFX10 -> DXIL Translator & Optimizer)

1. **Bounded `RayQuery::Proceed()` Traversal Cap (`VICTORY_RAY_PROCEED_LIMIT`, default `512`)**
   - `crates/victory-shader/src/emit/rayquery.rs`, `crates/victory-shader/src/lib.rs`
   - Wraps `dx.op.rayQuery_Proceed` (op 180) in a bounded `i32` induction PHI loop (`0` = unbounded) and invokes `dx.op.rayQuery_Abort` (op 181) if traversal reaches the cap while `Proceed()` still returns `true`, preventing infinite GPU shader hangs and TDRs on degenerate BVH geometry.

2. **Opt-in Fast-Lighting RT Codegen (`VICTORY_FAST_LIGHTING=1`)**
   - `crates/victory-shader/src/emit/rayquery.rs`, `crates/victory-shader/src/lib.rs`
   - Clamps ray `TMax` (`min(tmax, max(cap, tmin))`) on classified GI (`VICTORY_RT_GI_TMAX`, default `20.0`), alpha-gather (`min(gi_tmax, 14.0)`), and reflection (`VICTORY_RT_REFL_TMAX`, default `40.0`) shaders, and promotes non-volume primary GI rays (`VICTORY_RT_GI_FORCE_OPAQUE`, default `1` under fast lighting) to `RAY_FLAG_FORCE_OPAQUE` while preserving `RAY_FLAG_FORCE_NON_OPAQUE` on auxiliary back-face volume classification sites (`Commit::Ne(0xfe)`).

3. **Read-Only Texture & Buffer SRV Loop-Invariant Code Motion (`VICTORY_LICM_READS`, default `1`)**
   - `crates/victory-shader/src/emit/bitcode/opt.rs`, `crates/victory-shader/src/emit/bitcode.rs`
   - Hoists loop-header-resident read-only `dx.op.textureLoad`, `dx.op.sampleLevel`, `dx.op.rawBufferLoad`, and `dx.op.bufferLoad` calls into the single non-loop preheader when the natural loop contains zero memory/UAV/atomic side effects and all operands (including the resource handle) are loop-invariant.

4. **4-Bit Value-Aware `LowBits` Alignment Lattice**
   - `crates/victory-shader/src/emit/bitcode/opt.rs`
   - Replaces boolean low-zero tracking with a 4-bit `(known, value)` lattice propagated across `ConstInt`, `Add`, `Sub`, `Mul`, `IMad`, `Shl`, `LShr`, `AShr`, `And`, `Or`, `Xor`, `ZExt`/`Trunc`, `Select`, and cycle-guarded `Phi` recurrences, unlocking wider coalesced `Load2`/`Load4` raw-buffer vectorization on `base + 4`, `base + 8`, and `base + 12` address chains.

5. **Thread-ID & Wave-Lane Integer Upper-Bound Seeding**
   - `crates/victory-shader/src/emit/shader.rs`, `crates/victory-shader/src/emit/bitcode/opt.rs`
   - Records exact `[0, dim - 1]` upper bounds on `dx.op.threadIdInGroup`, `[0, gx*gy*gz - 1]` on `flattenedThreadIdInGroup`, and `[0, wave_size - 1]` on `waveGetLaneIndex` into `Module::unsigned_max`, enabling downstream `LShr`/`And`/`ZExt` elimination on thread-indexed address math.

6. **Software BVH Shared 64-Byte Prefix Load, Unsigned Box Keys & Packed Triangle Corner Offsets**
   - `crates/victory-shader/src/emit/intersect.rs`
   - Hoists the common `Load4` (`0..64` B) ahead of the `BOX32` (`kind == 5`) vs `BOX16` (`kind == 4`) branch, replaces float unordered compares in the 4-child box sort network with unsigned integer `IULT` on sanitized positive IEEE-754 distance bits (`0xFFFF_FFFF` sentinel on miss), and packs the 3 triangle corner byte offsets (`12`, `24`, `36`) into a single 32-bit constant shifted per corner.

7. **Unconditional Dead Mesh-Shader Attribute Export Pruning (`VICTORY_PRUNE_MESH_EXPORTS`, default `1`)**
   - `crates/victory-shader/src/emit/lower.rs`
   - Prunes `storeVertexOutput` and `storePrimitiveOutput` writes unreferenced by the linked pixel shader whenever `MESH_INPUTS` is populated, eliminating dead attribute export bandwidth across all mesh pipelines.

8. **Wave64-on-Wave32 `v_readfirstlane_b32` Batching (`VICTORY_BATCH_RFL`, default `1`) & Safe Lane Shuffle (`VICTORY_SAFE_LANE_SHUFFLE=1`)**
   - `crates/victory-shader/src/emit/lower.rs`
   - Coalesces consecutive independent `v_readfirstlane_b32` instructions sharing the same EXEC guard (excluding waterfall, `own_bits`, `made_of`, and `scalars` fast-path arms) into one multi-dword LDS exchange and a single `GroupMemoryBarrierWithGroupSync` pair; adds opt-in host-wave-aware `WaveActiveBallot` guarding on divergent lane reads.

9. **RT Local Shadow Denoiser `1/9` Normalization Fix (`VICTORY_RT_SHADOW_DENOISE_FIX`, default `1`) & 1-RPP Tile Count Rule (`VICTORY_SHARP_SUN_SHADOWS=1`)**
   - `crates/victory-shader/src/emit/by_hash.rs`, `crates/victory-shader/src/lib.rs`
   - Word-verified pre-decode tail patch on `CS_DenoiseShadowMaskPoissonDisc` (`10496` B, `0x75e7806f`) and `CS_DenoiseShadowMaskPoissonDiscPacked` (`10624` B, `0xc2ba2d31`) multiplying the stride-2 3x3 neighbourhood sum by `1/9` so lit local-light shadows do not overflow the 6-bit shadow mask into the 2-bit penumbra field.
   - When `VICTORY_SHARP_SUN_SHADOWS=1` is active, patches `CS_CopyShadowTileCounts` (`1536` B, `0xc3fbd613`) to emit `8.0` workgroups per 16x16 tile across all three tile classes, matching the 1-RPP shadow replacement shaders.

---

## Track 2 — Replacement Shaders, Frame Generation, VRS, Ray Reconstruction & Post-FX

10. **Low-GI Temporal Resolve Normal-Rejection Fix (`34fb51b8a0312e82.compute.hlsl`)**
    - `shaders/replace/34fb51b8a0312e82.compute.hlsl`
    - Initializes `accNormalConf = 1.0f` before `if (normalRejParam > 0.0f)` so temporal accumulation is no longer zeroed out every frame when `normalRejParam == 0.0f`.

11. **16x Register-Cached Radix Histogram & Scatter (`b1317a69b11072be.compute.hlsl`)**
    - `shaders/replace/b1317a69b11072be.compute.hlsl`
    - Caches up to 16 keys (`4096` elements per workgroup) in VGPRs during the histogram pass to eliminate the second global VRAM read on `count <= 4096` dispatches and decouples LDS slot reservation from global scatter writes.

12. **Opt-in 1-RPP Ultra Sun Shadows (`VICTORY_SHARP_SUN_SHADOWS=1`)**
    - `crates/victory-gpu/src/shader_replace.rs`, `crates/victory-shader/src/emit/by_hash.rs`
    - Aliases the six reduced-rate (`1/2`, `1/4`, `1/8` RPP) tiled RT sun-shadow hashes to our compiled 1-RPP near/far replacements (`1250dc0656b3c091` and `813783478ebb80e6`), paired with the 8-groups/tile `CS_CopyShadowTileCounts` rule.

13. **Series-S UI Plane Empty-Texel Early Discard & Scene-Only Colour Filter (`VICTORY_COLOUR_FILTER`)**
    - `crates/victory-gpu/src/planes.rs`, `crates/victory-gpu/src/host.rs`, `crates/victory-gpu/src/dlssfg.rs`
    - Discards transparent `[0, 0, 0, 0]` HUD overlay pixels (`(flags & 4u) != 0u`) before running sRGB -> BT.2020 -> ST.2084 PQ `pow()` conversions (~85–95% of 4K HUD pixels).
    - Adds an opt-in scene-only natural-light colour filter (`VICTORY_COLOUR_FILTER=1` or custom white-balance/contrast/saturation/vibrance parameters) packed as tight 32-bit scalar root constants and routed through `planes::record(..., false)` on non-blended world presents while leaving UI planes untouched.

14. **DLSS Neural Radiance Exact 8-Bit No-Op Early Exit (`dlss/nr/shader.hlsl`)**
    - `crates/victory-gpu/src/dlss/nr/shader.hlsl`
    - Preserves untouched 10-bit/HDR source texels bit-for-bit (encoding `linear_to_srgb` when `g_src_srgb != 0`) whenever quantized 8-bit `shown` and `given` match, avoiding PQ/BT.2020 round-trip quantization drift.

15. **DLSS Ray Reconstruction Sky Hit Distance (`65504.0`) & 4-Tap Depth-Weighted Hit Upsample**
    - `crates/victory-gpu/src/rr/convert.rs`
    - Sets sky (`depth == 0.0` or unwritten G-buffer) specular hit distance to `65504.0` (FP16 max) instead of `0.0` to prevent sky-edge contact darkening, and upsamples half-resolution `hit_in` buffers with a 4-neighbour bilateral depth weight.

16. **Frame-Generation Rain Depth & Motion-Vector Stripper (`VICTORY_FG_RAIN_FIX`, default `1`)**
    - `crates/victory-gpu/src/dlssfg_rain.rs`, `crates/victory-gpu/src/dlssfg.rs`
    - Runs an FXC `cs_5_1` compute pass (structured with true short-circuiting conditional branches) over FG depth and motion-vector copies using `View::clip_to_clip_of` camera reprojection. Thin falling rain streaks (`> 2 px` downward non-camera velocity, `<= 16` matching neighbours in a strided 9x9 window) inherit the farthest non-falling horizontal neighbour's depth and motion vector across DLSS-G and FSR-FG, with consistent `DXGI_FORMAT_R32_FLOAT` depth tagging across camera cuts.

17. **Quantized Static & Imposter Sampler Negative Mip Bias (`VICTORY_MIP_BIAS_STATIC=1`)**
    - `crates/victory-gpu/src/pipeline/samplers.rs`
    - Applies quantized `1/8`-LOD negative mip bias to eligible bilinear/anisotropic static and inline imposter samplers while pre-registering biased variants in the deterministic `TITLE` table so NVIDIA PSO blob caching remains intact.

18. **Hardware Tier-1 `2x2` VRS (`VICTORY_FAST_VRS=1`) & Live Per-Part RT Mask (`VICTORY_RT_PARTS_OFF`)**
    - `crates/victory-gpu/src/draw.rs`, `crates/victory-gpu/src/host.rs`, `crates/victory-gpu/src/worldprops.rs`
    - Enables `D3D12_SHADING_RATE_2X2` on single-sample 1-or-2-RTV `RGBA16F` depth-tested forward passes when requested, automatically resetting to `1x1` on all other title passes and internal `HostList::twin_out` / `worldprops` draws.
    - Adds zero-recompile per-part RT toggling (`VICTORY_RT_PARTS_OFF=reflections,gi,shadows`) by substituting the empty TLAS on disabled RT dispatches while keeping gameplay raycasts active.

---

## Track 3 — `victory-gpu` Runtime, Stutter Elimination, VRAM & RT Remap

19. **Batched Retired-Object & Sweep-Free Reclamation (`VICTORY_RETIRE_RELEASE_BATCH`, default `4096`)**
    - `crates/victory-gpu/src/host.rs`, `crates/victory-gpu/src/host/sweepfree.rs`, `crates/victory-gpu/src/renderopt.rs`
    - Caps per-frame `bury()` reclamation to `4,096` completed objects (bypassing the cap when over VRAM budget, above `250,000` queued items, when GPU queues are idle, or at explicit `Host::settle` sync points) and enables background `victory-reaper` COM `Release()` offloading (`VICTORY_OPT_RELEASE_HELD`) by default.

20. **D3D12 Driver Background Processing Control (`VICTORY_D3D12_BACKGROUND=0`)**
    - `crates/victory-gpu/src/host.rs`, `crates/victory-gpu/src/pipeline/manifest.rs`
    - Queries `ID3D12Device6::SetBackgroundProcessingMode` to allow disabling asynchronous driver shader background optimization threads on CPU-constrained systems.

21. **Suspend/Resume-Aware GPU Wait Watchdog (`VICTORY_CARD_WAIT_RESUME_S`, default `5`) & Swapchain Retry Cap (`VICTORY_SWAPCHAIN_RETRY_MAX`, default `16`)**
    - `crates/victory-gpu/src/host/cardwait.rs`, `crates/victory-gpu/src/host.rs`
    - Detects OS sleep/hibernate jumps across 500 ms `WaitForSingleObject` slices so waking a sleeping PC never triggers a false GPU hang abort, and bounds consecutive `ResizeBuffers` failures.

22. **Always-On TLAS Transform Sanitization, O(1) Murmur3 Hash-Table BLAS Remap & `Quant24`-Bounded `VICTORY_RT_NEAR_RADIUS`**
    - `crates/victory-gpu/src/rt.rs`, `crates/victory-gpu/src/sparse.rs`
    - Validates finite rows and non-zero finite 3x3 determinants on every TLAS instance in `INSTANCES` HLSL (neutralizing degenerate NaN/singular instances to empty identity before DXR build).
    - Replaces the O(log N) GPU binary search over sorted BLAS pairs with an O(1) `<= 50%` load-factor open-addressed Murmur3 hash table.
    - Encodes conservative per-BLAS local-space `Quant24` bounding-sphere `reach_code`s into the low 6 bits of 256-byte-aligned BLAS addresses for opt-in camera-relative `VICTORY_RT_NEAR_RADIUS` culling (never culling unknown-extent meshes and disabling `PERFORM_UPDATE` when active), plus `VICTORY_RT_SERIAL_BUILDS=1` and `VICTORY_RT_DEFER_UNMAP`.

23. **Cold-First Kept-Mip Eviction & 2,048-Entry Ghost Cache**
    - `crates/victory-gpu/src/mips.rs`
    - Splits `Store` into cold (`reuses == 0`) and hot (`reuses > 0`) FIFO queues so one-hit streaming mips evict before reused textures, backed by a 2,048-entry ghost ring tracking thrashing assets.

24. **Submit-Ahead Adaptive Micro-Spin (`VICTORY_SUBMIT_SPIN_US`, default `25`)**
    - `crates/victory-gpu/src/submitahead.rs`
    - Spins briefly with `_mm_pause()` on `> 4`-core hosts before entering condition-variable sleep to shave OS thread-wake latency off command-list submission handoffs.

---

## Track 4 — `victory-hle` & `victory-loader`

25. **High-Resolution Waitable Timer for `Sleep(1..=2)` (`VICTORY_HIRES_SLEEP`, default `1`)**
    - `crates/victory-hle/src/modules/waits.rs`
    - Services short non-audio title `Sleep(1..=2)` calls with a thread-local `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` handle instead of Win32 `Sleep`, preventing 15.6 ms timer-tick oversleeps on pool and streaming spin-polls.

26. **DirectStorage Worker `catch_unwind` Isolation & Unwind-Safe Guards**
    - `crates/victory-hle/src/modules/dstorage.rs`, `crates/victory-hle/src/modules/dstorage/stats.rs`
    - Wraps worker `execute` calls in `std::panic::catch_unwind` returning `E_FAIL` so a decoder panic never leaks staging budget or deadlocks loading screens, with RAII `Drop` guards ensuring `victory_gpu::kernel_wrote` and diagnostic phase timers always close cleanly on unwind.

27. **DirectStorage RAM Cache Expansion to Decoded BCPack Blocks**
    - `crates/victory-hle/src/modules/dstorage/inflate_cache.rs`, `crates/victory-hle/src/modules/dstorage.rs`
    - Caches decoded `BCPACK` and two-stage `ZLIB | BCPACK` outputs (keyed by `(source, format, size, intermediate_size)`) inside the sharded second-chance RAM cache.

28. **Asynchronous `XGameSave` Reads, Quota Queries & Container Deletes (`VICTORY_ASYNC_SAVES`, default `1`)**
    - `crates/victory-hle/src/modules/xgamesave.rs`
    - Copies title arguments upfront and executes filesystem reads, quota walks, and deletes inside `xasync::pending_with` worker closures rather than blocking the calling gameplay thread.

29. **Small-Texture (`< 64 KiB`) 2 MiB Page Commit Leak Guard (`VICTORY_NO_SMALL_2M_LEAK`, default `1`)**
    - `crates/victory-hle/src/modules/xmem.rs`
    - Refuses sub-64 KiB `PAGES_2M | MEM_COMMIT` (`flags == 0x283`, `protect == 0x2004`) probes in `XMemVirtualAlloc` so the title routes small textures to its tracked GPU heap instead of leaking 2 MiB virtual ranges.

30. **32 MiB Sharded Short-Clip XApu Opus PCM Cache (`VICTORY_APU_PCM_CACHE`, default `1`)**
    - `crates/victory-hle/src/modules/apu.rs`
    - Caches decoded PCM frames for short repeated Opus clips (`<= 64` frames) across 16 FNV-1a shards, replaying deferred packets into the live decoder state only if a clip diverges mid-stream.

31. **Near-Stub Jump Helper & Form-2 15-Byte `CLZERO` Loop Patching**
    - `crates/victory-loader/src/detour.rs`, `crates/victory-loader/src/lib.rs`, `crates/victory-loader/src/console_insn.rs`
    - Exports `victory_loader::jump_stub` alongside `call_stub`, and extends static `CLZERO` patching on Intel CPUs to rewrite the 15-byte two-register (`mov reg, rcx; add rcx, 64; clzero; cmp rcx, limit; jb`) loop into a deduplicated near-thunk call with overlap filtering against Form-1 sites.

---

## Track 5 — `apps/victory` Title CPU, High-FPS Stability & Visual Hooks (Retail `1.0.2.1`)

32. **Near-Image RX Stub Utility & BLAKE3 Whole-Function Verification (`apps/victory/src/patch_util.rs`)**
    - Allocates `PAGE_EXECUTE_READ` trampolines within `+-2 GiB` of the mapped executable and verifies patch sites by short anchor bytes or runtime BLAKE3 digests without storing game code in the repository.

33. **Job-Worker Dekker Lost-Wakeup Fix (`VICTORY_JOB_WORKER_FIX`, default `1`), Native Console Preset Selector (`VICTORY_CONSOLE_PRESET`) & Watchdog Hold (`VICTORY_HOLD_WATCHDOG=1`)**
    - `apps/victory/src/hooks.rs`
    - Reorders the 28-byte worker idle-mark sequence at `+0x221_C381` so workers publish idle state (`xchg [rsi+0x10], eax`) ahead of polling both linked and local queues.
    - Adds opt-in native `presets.zmt` selection at `+0x5B5_6BD1` and opt-in hang-watchdog hold for long shader-warming/debug runs.

34. **BLAKE3-Verified Streaming Bitmark Test-Before-`lock or` & Pre-Render `prefetcht0` (`VICTORY_TUPDATE_OPT`, default `1`)**
    - `apps/victory/src/tupdate.rs`
    - Rewrites `+0x4D9_EDF0` to test residency bitmap bits before issuing `lock or`, and adds `prefetcht0` lookahead to the pre-render bucket claim loop at `+0x4EE_A9A0`.

35. **TTAS Critical-Section Spin, MPMC Queue `pause` & Lock-Free `g_frameheap` Allocator (`VICTORY_SPIN_FIXES`, default `1`)**
    - `apps/victory/src/spin_fixes.rs`, `apps/victory/src/heap_events.rs`
    - Replaces blind `lock cmpxchg` spinning in `sysCriticalSectionToken::Lock` (`+0x4B8A`) with a bounded 1,024-iteration test-and-test-and-set inline `pause` loop; inserts `pause` into the MPMC pop retry loop (`+0x4D9_DA60`); detours `g_frameheap` (`+0x3_1E30`) to binary-GCD/LCM CAS bump allocation with an 8 KiB thread-local piece cache on non-`written_back` heaps (keeping `g_frameheap_state[1..=3]` exact to the byte for `heap_events::flip_ranges`).

36. **7-Part High-FPS & Multi-Core Stability Suite (`VICTORY_STABILITY_FIXES`, default `1`)**
    - `apps/victory/src/stability.rs`
    - `event_pool` (`+0x55D_43A0`, `+0x0AD_5DB0`): 64-bit bitmask pool allocators fixing bit-31 sign-extension wipe and slot-64 OOB returns.
    - `x3d_fixes`: expands `0x2B86_8553` job contexts (`3 -> 16`), guards `fwPool` (`+0x524_7960`) with a recursive Win32 `CRITICAL_SECTION` while draining starter jobs on the submitting thread (`+0x267_7460`), guards null interior AABB pointers (`+0x1CE_2CE0`), and skips uninitialized global cbuf uploads (`+0x4FB_65D0`).
    - `vehicle_lod` (`+0x314_BC94`): deduplicates and caps queued vehicle LOD updates before `alloca` to prevent pause-menu stack overflow.
    - `entity_lookup` (`+0x50E_B750`): bounds Swiss-table probe loops when all control bytes are non-empty (`0x80` tombstones).
    - `task_delete_sync` (`+0x220_E92D`), `entity_components` (`+0x31D_1AE5`, `+0x321_B2EC`), and `page_transitions` (`+0x5A3_4338`): serializes task deletion against worker drains, guards null entity component lookups, and resets stale UI page-transition indices.

37. **Visual Fidelity Bundle (`VICTORY_VISUAL_FIXES`, default `1`) & Full/Raw Reflections (`VICTORY_RAW_REFLECTIONS=1`)**
    - `apps/victory/src/visual_fixes.rs`, `apps/victory/src/gi_ultra.rs`, `apps/victory/src/run.rs`
    - `cull_area` (`+0xA1_C6C9..+0xA1_C914`): computes far frustum corners in `f64` to eliminate `f32` matrix-inversion foliage pop-out flicker.
    - `photo_flash` (`+0x17C_1B25`) & `phone_exposure` (`+0x3C2_3680`, `+0x3C3_5F40`): fixes washed-out >30 FPS phone camera captures and auto-exposure resets.
    - `glass_scene` (`+0x20_5046`): binds the live scene copy on `GlassScene` passes `0xB`/`0x2B` for accurate glass refraction.
    - `gi_ultra`: bypasses redundant reflection upscaling (`+0x6B4_DF58 = 0`) when full-grid reflections are active and adds opt-in `VICTORY_RAW_REFLECTIONS=1` for DLSS Ray Reconstruction.

38. **Boot-Race Loading-Draw Guard, Opt-In 80k Draw Records & Persistent World LOD Scale Hold**
    - `apps/victory/src/record_room.rs`, `apps/victory/src/mips.rs`
    - Defers `+0x4FD_1C39` loading draws (returning `eax = 0`) until `+0x8FC_017C == 1`, adds opt-in `VICTORY_DRAW_RECORDS_80K=1` native pool sizing (`+0xCC_83EC`, guarded off on `--console series-s` where `laid_out` dynamically clamps to `region_size`), and holds `lod_scale > 1.0` (`+0xA15_E200`) across startup initialization resets (`+0x1DF_5040`).

---

## Wave 2 — Audio DSP, GPU Visuals/Memory/Pacing, Shader Waterfalls & Full Stability Coverage

39. **AVX2+FMA Radix-4 Partitioned-Convolution FFT**
    - `crates/victory-hle/src/modules/dsp.rs`
    - Precomputes four fused radix-4 stage twiddle tables (`s = 8, 32, 128, 512`) in `FftPlan` and replaces the 8-pass radix-2 loop (`stages 3..11`) in `simd::fft_stages` with 4 fused AVX2+FMA radix-4 passes (`radix4_stage_avx2`), halving full-array FFT memory traffic while keeping `VICTORY_DSP_SIMD=0` scalar fallback and matching scalar PCM output within `1.5e-6`.

40. **Depth-Aware Bilateral 3x3 LDS Local RT Shadow Denoiser**
    - `shaders/replace/b1eb5db361c10621.compute.hlsl`, `shaders/replace/c07823591d4c66c0.compute.hlsl`
    - Publishes each lane's linear depth into `groupshared float xch_z[64]` (`0.0` for radius-0 early-out lanes) alongside `xch[64]` and gates the 8 stride-2 neighbours on `abs(nz * rcp_z - 1.0) < 0.0025` (plus tile-half matching on the dual-tile variant `c07823591d4c66c0`), normalizing by accepted tap count to eliminate silhouette shadow bleeding.

41. **FSR-FG 2x SDR Midpoint Edge Guard (`VICTORY_FG_EDGE_GUARD`, default `adaptive`)**
    - `crates/victory-gpu/src/dlssfg_edge.rs`, `crates/victory-gpu/src/dlssfg.rs`
    - Runs an FXC `cs_5_1` pass in-place on `pictures.generated[0]` right after `fsrfg::generate` (while still in `UNORDERED_ACCESS`, before HUD composition), suppressing fast-motion edge trails, border leaks behind slower foreground layers, and half-frame road seams; maintains a dedicated previous-motion copy texture for adaptive border blending and skips cleanly on HDR/cuts/missing typed UAV load.

42. **512 MiB Connected-Component Alias-Pool Heap Chunking (`VICTORY_ALIAS_HEAP_MAX_MB`, default `512`)**
    - `crates/victory-gpu/src/poolheap.rs`
    - Partitions each heap-flags class into connected components under `shares[i][j]` and packs components largest-first into `<= 512 MiB` heap bins for both placed and tiled alias pools, preserving 100% of physical-page aliasing while preventing wholesale WDDM evictions on 8–12 GiB GPUs.

43. **Vendor-Agnostic D3D12 Title-Frame GPU Timestamp Pacer (`VICTORY_GPU_PACER`, default `auto`)**
    - `crates/victory-gpu/src/pacer.rs`, `crates/victory-gpu/src/host.rs`, `crates/victory-gpu/src/reflex.rs`, `crates/victory-gpu/src/frame.rs`
    - Wraps graphics-queue `ExecuteCommandLists` batches with pre-recorded `D3D12_QUERY_HEAP_TYPE_TIMESTAMP` + `ResolveQueryData` command lists into a persistently-mapped readback ring, calibrates against QPC via `GetClockCalibration` (25% EMA every 500 ms), and runs an Anti-Lag-2-style control law before `reflex::tick_begin` whenever NVIDIA Reflex and Intel XeLL are inactive.

44. **Compute Buffer Waterfall Elimination (`s_andn2_wrexec` + `s_cbranch_scc1`) & Stride-to-Byte Descriptor Unwrapping**
    - `crates/victory-shader/src/resource.rs`, `crates/victory-shader/src/structure.rs`
    - Extends `Tracer::waterfall` and `clear_after_loop` to prove single-block compute waterfalls closing on `s_*_wrexec_b32/b64` + `s_cbranch_scc1`, and teaches `Tracer::loaded` to unwrap the 6-op structured-to-raw-bytes buffer descriptor patchup (`s_and_b32 0xc000_ffff`, `s_mul_i32(max(bfe, 1))`, `s_or_b32 0x3000_0000`) so bindless compute buffer fetches lower directly to single-pass SM 6.6 `NonUniformResourceIndex`.

45. **`v_log_f32` RDNA2 Subnormal Flush-to-Zero Guard**
    - `crates/victory-shader/src/emit/lower.rs`
    - Flushes f32 subnormal inputs (`|x| < 2^-126`) to `+0.0` before `dx.op.unary.f32(Log)` when `!fast_fp()`, matching RDNA2 FTZ semantics (`-inf`) on IEEE-denorm host GPUs.

46. **5 Additional High-FPS & Session-Teardown Stability Fixes (Retail `1.0.2.1`)**
    - `apps/victory/src/stability_extra.rs`, `apps/victory/src/stability.rs`
    - `script_shutdown_gc`: drains `+0x67_1F60` pending async script callbacks and loops `ShutdownGC` (`+0x404_6C20`, up to 64 passes) before custom-pool teardown (`+0x3E0_8E30`).
    - `world_clear_sync`: defers ambient-entry pool (`+0xA04_EC10`) active-bit publication with `lock or` until after construction and adds the missing simulation DAG dependency (`Node 13 -> Node 18`).
    - `ccd_pair_lookup`: adds sentinel, bounds, generation, and null guards across the physics CCD pair worker (`+0x573_7D0 -> +0x51C_3480 -> +0x2FE_AC0`).
    - `secmo_colliders`: rebuilds dirty SecMo Swiss tables on collider overlap (`+0x4F0_14E0`) and marks tables dirty across pre-reserve reallocations and `add_*` helpers.
    - `leg_ik_bound`: guards all six Leg/Foot IK solver functions against null `[comp_32 + 0x928]` physics bounds.

47. **+512 MiB Main Heap Table Expansion (`VICTORY_MAIN_HEAP_GROW`, default `1`)**
    - `apps/victory/src/hooks.rs`, `apps/victory/src/run.rs`
    - Expands retail `1.0.2.1` main heap sizes (`+0x618_6258` Series S `1162 -> 1674 MiB`, `+0x618_62A8` Series X `1172 -> 1684 MiB`) by +512 MiB before title startup.

---

## Wave 3 — Cold-Boot Packs, TDR Resilience, First-Person, Multi-Layer RR, XOR Detiling, Shader IR, Radiance Cache & Launcher/F10 Integration

48. **Single-File Memory-Mapped PSO Blob Pack (`VICTORY_BLOB_PACK`, default `1`)**
    - `crates/victory-gpu/src/pipeline/pack.rs`, `crates/victory-gpu/src/pipeline/blobs.rs`
    - Folds loose `blobs/<xx>/<rest>` pipeline blobs into a self-verifying `pack-v1.bin` mapped read-only (`FILE_SHARE_READ`) with atomic `pack-v1.next` staging/promotion, loose-override reconciliation, and async `VirtualUnlock` working-set trimming (`VICTORY_BLOB_PACK_THRESHOLD`).

49. **Post-TDR Recent-Blob Auto-Purge & One-Shot Auto-DRED (`VICTORY_TDR_PURGE`, `VICTORY_AUTO_DRED`, default `1`)**
    - `crates/victory-gpu/src/pipeline/blobs.rs`, `crates/victory-gpu/src/host.rs`, `crates/victory-gpu/src/pipeline.rs`
    - Writes a `tdr-recovery.marker` on `DXGI_ERROR_DEVICE_REMOVED`/`HUNG`/`RESET`/`DRIVER_INTERNAL_ERROR` and consumes it once on the next gameplay launch to purge recently modified PSO blobs (`VICTORY_TDR_PURGE_SECS`, default `1800` s) and auto-enable DRED breadcrumbs + page-fault diagnostics.

50. **4M-Entry Scene Queue Relocation (`VICTORY_SCENE_POOL_4M`, default `1`) & Opt-In 256 MiB Constant-Heap Overflow (`VICTORY_CONSTANT_HEAP_OVERFLOW`, default `0`)**
    - `apps/victory/src/scene_pool.rs`, `apps/victory/src/constant_heap.rs`, `apps/victory/src/run.rs`
    - Relocates the 47,500-entry scene queue (`+0x940_BFF0`) to a 4,194,304-entry `VirtualAlloc` buffer within ±1.75 GiB (retargeting all 47 sites), and adds an opt-in 256 MiB demand-committed constant-heap overflow tail in 4 MiB chunks.

51. **Polished Native First-Person Suite (`VICTORY_FIRST_PERSON_SUITE`, default `1`)**
    - `apps/victory/src/first_person_suite.rs`, `apps/victory/src/first_person_fov.rs`, `apps/victory/src/run.rs`
    - Integrates View-button 4th-step first-person cycling, Camera menu `1 / 2 / 3 / 4` entry, sub-camera black-fade suppression, pool cue aiming, radio-dancing eye/body animation fixes, two-wheeler shoulder look lift, gas-can pour/throw fix, phone put-away ease-out, and live FOV hook compatibility.

52. **Adaptive Mip-Streaming Pacer, Pressure-Aware Holder & Aim-Ahead Prefetcher (`VICTORY_MIP_PACE`, `VICTORY_MIP_HOLD`, `VICTORY_MIP_AHEAD`, default `1`)**
    - `apps/victory/src/mips_pace.rs`, `apps/victory/src/mips.rs`
    - Measures render-thread headroom to pace mip-upgrade bursts, holds unreferenced texture groups across a sliding 2 s surge window under low memory pressure, and pre-raises aim-zoom detail when calm on foot.

53. **DLSS-RR Multi-Layer Guide Merging & 9x9 Karis Firefly Damper (`VICTORY_RR_GLASS_GUIDES`, `VICTORY_RR_FIREFLY_DAMPER`, default `1`)**
    - `crates/victory-gpu/src/rr.rs`, `crates/victory-gpu/src/rr/{convert,gbuffer,raw,water}.rs`, `crates/victory-gpu/src/dlss.rs`
    - Adds front-to-back reverse-Z Opaque + Water + Glass guide merging (`keep_glass` / `merge_glass`) and a 9x9 surface-aware Karis spatial firefly damper wired directly into `DLSS.Input.Color`.

54. **Full GFX10.3 RB+ XOR + Packed Mip-Tail GPU Detiler (`VICTORY_DETILE_GPU_XOR`, default `1`)**
    - `crates/victory-gpu/src/detile_gpu.rs`
    - Extends GPU detiling to all 8 GFX10.3 XOR swizzle modes (`SW_64KB_*_X/T`, `SW_4KB_*_X`) with `pipe_bank_xor` and packed 4/64 KiB mip-tails, 4-element coalesced vector strips, and 6-mip single-dispatch batching.

55. **Opt-In PS5-Pro-Style Alpha-Tested Foliage RT Sun Shadows (`VICTORY_SUN_ALPHA_RT`, default `0`)**
    - `crates/victory-shader/src/emit/{sun_alpha,rayquery,sites}.rs`, `crates/victory-shader/src/lib.rs`, `crates/victory-gpu/src/pipeline/host.rs`
    - Pattern-matches sun-cone penumbra width in near RT sun-trace shaders and injects SM 6.6 `ResourceDescriptorHeap` barycentric UV + cone-LOD alpha testing (including layer-2 palette tests) inside the lifted RayQuery candidate callback.

56. **Bidirectional F32 Cleanliness (`VICTORY_FP_CLEAN`), BDD Acyclic Lane-Demand (`VICTORY_LANE_DEMAND`) & Dual-Waterfall Fusion (`VICTORY_FUSE_WATERFALLS`, default `1`)**
    - `crates/victory-shader/src/emit/{fp_clean,lane_values,fuse_waterfalls,lower,mod}.rs`, `crates/victory-shader/src/lib.rs`
    - Proves host-safe non-denormal / `no_flt_min` / `no_zero_sign` properties to elide redundant software FP guards, collapses redundant EXEC/cndmask selects via node-budgeted ROBDD lane demand, and fuses paired wide+narrow compute waterfalls into one loop.

57. **Opt-In & Live-Toggleable World-Space GPU Radiance Cache (`VICTORY_LIGHT_CACHE`, default `0`)**
    - `crates/victory-gpu/src/light_cache.rs`, `crates/victory-gpu/src/{draw,host,lib}.rs`
    - 6-pass FXC `cs_5_1` 4-way spatial-hash radiance cache (`524,288` slots, `16,384` regions) wired into GI and rough-reflection compute dispatches with Enhanced Global Barriers and zero overhead when off.

58. **Opt-In & Live-Toggleable Instanced Early-Z Occlusion-Query Box Batcher (`VICTORY_OCCLUSION_BATCH`, default `0`)**
    - `crates/victory-gpu/src/occlusion_boxes.rs`, `crates/victory-gpu/src/{draw,query,host,list,lib}.rs`
    - Coalesces up to 256 consecutive early-Z occlusion visibility boxes into one instanced `DrawInstanced` + striped atomic compute resolve into `query::Answers`.

59. **Embedded Deck Launcher & In-Game F10 / F3-F9 Overlay Integration**
    - `launcher/crates/deck-{core,config}/src/*.rs`, `launcher/apps/victory-deck/src/{lib,views/settings}.rs`, `crates/victory-game/src/settings.rs`, `crates/victory-hle/src/settings{,/menu}.rs`, `crates/victory-gpu/src/overlay/painted.rs`
    - Exposes 26 curated Wave 1–3 controls in the Deck Launcher (4 live `settings.ini` keys synced with the in-game F10 overlay: `colour_filter`, `rt_parts_off`, `light_cache`, `occlusion_batch`, plus 22 backwards-compatible launch-env toggles/pills) and surfaces live `GPU PACER` and `RCache` status in the Medium F3/F9 HUD.

---

## Wave 4 — Loader Instruction Patching, QPC Spin Pacing, Adaptive VRAM, Batched RT Decode & Shader Precision

60. **Static Load-Time Patching of `clwb`, `monitorx`, and `mwaitx` (`VICTORY_PATCH_CONSOLE_INSN`, default `1`)**
    - `crates/victory-loader/src/console_insn.rs`, `crates/victory-loader/src/relocate.rs`, `crates/victory-loader/src/windows.rs`
    - On CPUs without native `CLWB` or `MONITORX`/`MWAITX`, conservatively decodes `.pdata` functions with `iced-x86` (skipping any function containing invalid bytes) and rewrites `clwb` / `monitorx` to canonical NOPs and `mwaitx` to `pause; nop` in place at load time, eliminating `#UD` VEH traps.

61. **Automatic `QueryPerformanceCounter` Spin-Wait Pacing (`VICTORY_QPC_SPIN_PACE`, default `1`)**
    - `crates/victory-loader/src/counter_polls.rs`, `crates/victory-loader/src/lib.rs`, `crates/victory-loader/src/windows.rs`
    - Scans executable sections of mapped title images and DLLs with `iced-x86` for tight `lea rcx, [mem]; call [rip+QPC]; cmp; jl/jg` spin-wait loops whose deadline resides in a callee-saved register, redirecting the IAT call to a near stub backed by a thread-local high-resolution waitable timer (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`) with a 0.4 ms wakeup margin and 50 ms cap.

62. **Subrender Recording Constant-Block Expansion `32 -> 128` (`VICTORY_RECORDING_BLOCKS_128`, auto-ON above 5 threads)**
    - `apps/victory/src/subrender.rs`
    - Byte-verifies the retail `1.0.2.1` recording-block reader and share call site (`+0x43C_3A45`), widening the pool from 32 to 128 blocks (`+96` spare blocks) so 6–8 subrender recording workers never starve waiting for constant pages.

63. **HDR Launch Calibration Race Sync & Display-Peak Clamping (`VICTORY_HDR_CALIBRATION_SYNC`, default `1` in HDR10)**
    - `apps/victory/src/visual_fixes.rs`, `apps/victory/src/hooks.rs`
    - Cooperates cleanly with the unified `SettingsManager::update` detour (`+0xCA_B420`) to hold a startup saved profile's pending settings apply until renderer init stage 2 has registered its settings listeners (20 s safety timeout) and clamps saved HDR calibration nits to the DXGI display peak.

64. **Reuse-Distance Self-Tuning Kept-Mip Cache & Burst-Dip VRAM Hysteresis (`VICTORY_ADAPTIVE_KEPT`, `VICTORY_VRAM_HYSTERESIS`, default `1`)**
    - `crates/victory-gpu/src/mips.rs`, `crates/victory-gpu/src/cardmem.rs`
    - Adds a 64×128 MiB byte-clock reuse-distance histogram (`Reuse`) and cost-weighted `(tier, worth, tick)` ranking (preserving strict cold-before-hot eviction and ghost promotion) so the kept-mip cache scales up to 2 GiB on large cards when reuse warrants it and shrinks automatically to the 93.75% working set, damped by a 50-sample `VramLoad` burst-dip cushion while honoring explicit `VICTORY_KEPT_MIPS_MB` overrides.

65. **2D Bucketed Batched RT Geometry Decode & Opt-In Fast-Build Rehydration (`VICTORY_RT_BATCH_DECODE`, default `1`; `VICTORY_RT_REHYDRATE_FAST_BUILD`, default `0`)**
    - `crates/victory-gpu/src/rt.rs`
    - Adds `DECODE_BATCH` and `POSITIONS_BATCH` `cs_5_1` shaders that collapse multiple Meshlet-IB / Quant24-VB decode jobs sharing a source buffer and output buffer into power-of-two width buckets driven by a single per-list scratch upload (`Dispatch(max_groups, count_y, 1)`), preserving `LastDecode` deduplication and single-job fallback, plus opt-in `PREFER_FAST_BUILD` on rehydrated BLASes.

66. **Packed-Mask Scalar Recovery (`crates/victory-shader/src/emit/packed_mask.rs`)**
    - `crates/victory-shader/src/emit/packed_mask.rs`, `crates/victory-shader/src/emit/lower.rs`, `crates/victory-shader/src/lib.rs`
    - Recovers exact numeric words packed via `s_and_b32`/`s_or_b32`/`s_xor_b32` from scalar registers reused across EXEC masks in `MaskData::Console` mode and filters impossible forward-branch PHI edges.

67. **Opt-In Zero-`f64` Double-Single Exact Trig-Turns (`VICTORY_EXACT_TRIG`, default `0`)**
    - `crates/victory-shader/src/emit/turns.rs`, `crates/victory-shader/src/emit/lower.rs`, `crates/victory-shader/src/lib.rs`
    - Lowers `v_sin_f32`/`v_cos_f32` via quadrant reduction onto `[0, 1/8]` and a pure-`f32` compensated Horner Taylor polynomial (`FMad`, zero `f64`/`u64` ops) within 1 ULP of double precision across all normal angles (keyed into `victory_shader::SWITCHES`).

68. **Opt-In DLSS Neural Rendering Exact-No-Op HDR Delta Restore (`VICTORY_NR_HDR_DELTA`, default `0`)**
    - `crates/victory-gpu/src/dlss/nr/shader.hlsl`, `crates/victory-gpu/src/dlss/nr.rs`
    - Pairs hue-preserving `rgb / (1 + peak)` Reinhard proxy compression with exact quantized-8-bit linear BT.709 additive delta restoration in same-size HDR10 mode, keeping untouched pixels bit-exact and avoiding highlight ratio clamping artifacts.

---

## Remaining Tier-2 Experimental Roadmap

Three larger optional items remain deferred:

1. **Additional Native HLSL Compute Shader Replacements** — porting remaining hot compute shaders (`final_gather`, `primary_shade`, `probe_gather`, `ped_skinning`, `cloud_density`, `material_queue`, `ray_binning`) to SM 6.6 `ResourceDescriptorHeap` HLSL under `shaders/replace/`.
2. **Offline Shipped-Shader PSO Synthesis (`victory warm --shipped`)** — extracting shader layouts offline to pre-compile D3D12 PSOs before first play.
3. **D3D12 Tier-2 Sparse 2D Mip-Tail Tile Residency** — sub-resource 64 KiB tile mapping for packed mip tails alongside placed heap aliasing.
