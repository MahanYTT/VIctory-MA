# VIctory-MA v2026.12.29-ma.1 — Major Frame-Rate, Pacing & Memory Overhaul

## What Changed

### Frame Rate, Pacing & CPU Overhead
- **Smoother Reflex pacing:** Defaulted `VICTORY_SUBMIT_AHEAD` to opt-in (off) and widened Reflex GPU-busy hysteresis (`74%–86%`, 64-frame calm window) to eliminate alternating frame-time sawtooths and mid-gameplay Reflex flaps.
- **Faster draw & upload path:** Added lock-free per-frame `WholeGate` buffer refresh deduplication, standing PC copy-slab heaps (`VICTORY_COPY_SLABS` + `VICTORY_ONE_MAKER`), background draw-ahead buffer copy creation (`VICTORY_BUFFER_AHEAD`), fast descriptor table paths (`v2_fast`), radix-sorted shadow upload ranges, and ReBAR heap-feed acceleration.
- **CPU & title runtime wins:** Added AVX-512 software occlusion recompilation, title-side lock/allocator/collector micro-optimizations (`title_opt`, `script_rate`, `spin_fixes`, `subrender`), staged transactional static TLS rewriting, and `joinwake` wait optimizations.

### Shader Translator & GPU Passes
- **Blackwell & DXIL optimizer passes:** Added register-pressure tracking, cliff-table scheduling, bounded-loop and guard-break simplification, CBV rematerialization, PHI forwarding, float-bounds folding (`flm3` / `flm_bounds`), and native NVAPI op98 RT triangle-vertex fetch qualification.
- **Sun soft-shadow per-lane early cull:** Each lane now evaluates its own shadow cascade's filter-radius budget instead of disabling early culling screen-wide whenever cascade 0 overflows.
- **GI temporal probe resolve (`34fb51b8a0312e82`):** Deferred G-buffer and diffuse loads until after depth/plane acceptance, rejected sky taps before motion-vector fetches, and tightened young-history gating to skip redundant neighbourhood gathers on intentionally short-history surfaces — zero visual quality loss.

### Crisp Street Streaming & Lower Memory Footprint
- **Street streaming fix:** Defaulted `VICTORY_MIP_PACE` and `VICTORY_MIP_HOLD` to off (keeping `VICTORY_MIP_AHEAD` on) so high uncapped frame rates no longer starve approaching street texture mip upgrades or trigger streaming pauses.
- **Major RAM & commit reductions:** Defaulted `VICTORY_PRELOAD_NO_DEPTH` to `drawn` (avoiding pinning thousands of unseen shadow-caster PSOs in RAM), enabled unconditional post-startup `shed_dxil()` reloading on demand from disk cache, deferred `pack-v1.bin` working-set Standby trimming until after startup drains, and tightened default warm pager, DirectStorage inflate cache, mip read pool, copy-slab, and buffer-ahead memory budgets.
- **Visual & stability fixes:** Hardened D3D12MA allocator hooks, GPU detiling, DLSS Frame Generation / NR paths, DirectStorage buffered file opens, and first-person vehicle camera handling.
