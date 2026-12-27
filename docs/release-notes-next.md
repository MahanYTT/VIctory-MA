# VIctory-MA v2026.12.27-ma.1 — Native PC Renderer (Beta), Hardware-Aware Deck UI & Performance Overhaul

## What Changed

### Experimental Native PC Renderer (Beta) — Bundled in `victory.exe`
- **Single-file self-extracting bundle:** All five native PC renderer tools (`victory-native`, `victory-native-host`, `victory_native_game.dll`, `victory-shadermaker`, and `victory-packtool`) are LZ4-compressed directly inside `victory.exe` and unpack automatically into `%LOCALAPPDATA%\victory\native\bin\` when launching Native (Beta) — still only one `victory.exe` needed in your game folder.
- **Launcher & CLI integration:** Switch between **Default (D3D12.X)** and **Native (Beta)** in the Deck launcher (`Renderer`) or invoke `victory.exe native plan|prepare|play <game_dir>` from the command line, with live console progress output and automatic Direct3D / NVIDIA SDK staging.
- **Full shader & RT translation coverage:** Added complete 64-shader ray-tracing site tables (`emit/sites/table/*`, derivation, and local analysis) plus lane-held per-lane descriptor tracking in `lane_pairs` mode (resolving `CS_ProjDecalResolve_Scalarized`), translating and validating all **37,977** PC shader programs cleanly.

### Hardware-Aware Deck Launcher Redesign
- **Rebuilt pure-Rust Deck UI:** Polished instrument layout with true 0-frame idle CPU usage and sticky reset persistence.
- **Automatic GPU capability filtering:** Settings adapt to your detected GPU — NVIDIA-only options (DLSS, Ray Reconstruction, Reflex, 3×/4× Multi-Frame Generation) are hidden on AMD Radeon / Intel GPUs, AMD Anti-Lag 2 is hidden on NVIDIA GPUs, and non-RTX / GTX cards only expose supported features.

### Major CPU, GPU & Shader Performance Overhaul
- **Command submission & D3D12.X runtime:** 2-stage async thin-drain submission, 2-worker async command-list close (default on 12+ thread CPUs), O(1) root view cache, lock-free shader and RT walk guards, batched descriptor copy mirroring and null-slot batching, batched dynamic slot recycling and retirements, prewarmed worldprops pipelines, mmap PSO pack with low-RAM reclamation, adaptive VRAM/mip pacing, and title heap residency / Resizable BAR controls.
- **Shader translator & Ray Tracing:** Shared-value placement, `TranslatorFacts` optimization passes, raw Ray Reconstruction lowering, bounded `RayQuery::Proceed()`, `VICTORY_FAST_LIGHTING`, `VICTORY_LICM_READS`, 4-bit `LowBits` lattice, mesh export pruning, Wave32 entry-split/gone SSA ordering fixes, smooth lamp shadows, and RT lamp/sun shadow precision fixes.
- **Visuals, upscaling & Frame Generation:** AMD Anti-Lag 2 integration, 4K UI plane, DLSS Frame Generation rain fix (`VICTORY_FG_RAIN_FIX`), DLSS Ray Reconstruction water/layer and sky depth fixes, worldprops hardening, and vehicle first-person camera support.
- **Audio, input & stability:** Stereo WASAPI audio, SDL trigger rumble, per-shader first-bind lock, hit record bounds and 3D mesh guards, hair tables snapshot, subrender hardening, QPC frame pacing, TDR recovery, spin-wait fixes, and high-resolution sleep.
