<div align="center">

# VIctory-MA

**Native x86-64 Xbox Series X|S Compatibility Layer for Windows — Built for NVIDIA, AMD & Intel GPUs**

[![Downloads](https://img.shields.io/github/downloads/MahanYTT/VIctory-MA/total?style=for-the-badge&color=16a34a)](https://github.com/MahanYTT/VIctory-MA/releases)[![Latest Release](https://img.shields.io/github/v/release/MahanYTT/VIctory-MA?style=for-the-badge&color=2563eb)](https://github.com/MahanYTT/VIctory-MA/releases/latest)[![CI](https://img.shields.io/github/actions/workflow/status/MahanYTT/VIctory-MA/ci.yml?branch=main&style=for-the-badge&label=CI)](https://github.com/MahanYTT/VIctory-MA/actions/workflows/ci.yml)[![GPUs](https://img.shields.io/badge/GPUs-NVIDIA%20%7C%20AMD%20%7C%20Intel%20DX12%20SM%206.6-76b900?style=for-the-badge)](https://github.com/MahanYTT/VIctory-MA)

[![Platform](https://img.shields.io/badge/Windows-10%20%2F%2011%20x64-0078d4?style=for-the-badge)](https://github.com/MahanYTT/VIctory-MA)[![License](https://img.shields.io/badge/License-GPL--3.0--or--later-orange?style=for-the-badge)](LICENSE)

*Maintained by [MahanYTT](https://github.com/MahanYTT) · Native support for **NVIDIA GeForce (RTX 20–50)**, **AMD Radeon (RX 6000 / 7000 / 9000)**, and **Intel Arc***

[Quick Start](#quick-start) · [GPU & Upscaling Matrix](#gpu-upscaling--frame-generation-matrix) · [Key Features](#key-features) · [Controls & F10 Menu](#in-game-controls--menus) · [VISE Mods](#vise-script-extender--mods) · [CLI Commands](#cli-commands) · [Build From Source](#building-from-source) · [Docs](#documentation)

</div>

---

**VIctory-MA** runs a supported Xbox Series X|S title's **own x86-64 executable natively on Windows** with zero CPU emulation. It maps the binary directly into the host process, translates Xbox D3D12.X calls to PC DirectX 12, recompiles RDNA2 (GFX10) shaders to PC DXIL on the fly, and pairs native PC mouse/keyboard & DualSense controls with **DLSS (SR / RR / NR / FG / MFG)**, **AMD FSR 3.1 / FSR 4**, **Intel XeSS**, **Reflex 2 Frame Warp**, **DXR Ray Tracing**, **Vice Obsidian F10 UI**, and built-in **VISE v1.2.6** scripting & `.asi` plugin hosting.

> **Asset & Legal Policy:** This repository and its releases contain **no game files, executables, shaders, or assets**, and no proprietary NVIDIA, AMD, Intel, or VISE binaries. You must supply your own legally obtained dump of the supported Xbox Series build (`v1.0.2.1`). This project is not affiliated with or endorsed by the title's developer/publisher, Microsoft, NVIDIA, AMD, or Intel. See [docs/asset-policy.md](docs/asset-policy.md).

---

## Quick Start

### System Requirements

| Component | Minimum / Baseline | Recommended |
| --- | --- | --- |
| **OS** | Windows 10 1909+ x64 (Agility SDK 1.620.2 auto-fetched) | Windows 11 x64 *(Experimental Linux/Proton: [guide](docs/linux-proton.md))* |
| **CPU** | x86-64 with AVX2 / `x86-64-v3` (Intel SSE4a `insertq` / `clzero` / `clwb` handled automatically) | 8+ cores, strong single-thread performance |
| **RAM** | 16 GB (use **Series S** profile in F10 + SSD pagefile) | **32 GB+** (System Managed or 32 GB+ SSD pagefile) |
| **GPU** | DirectX 12 **SM 6.6** + **Enhanced Barriers** + **Mesh Shaders (`D3D12_OPTIONS7`)** — NVIDIA RTX 20+, AMD RX 6000+, or Intel Arc | 12–16 GB+ VRAM with **Resizable BAR enabled** (RTX 40/50 or RX 7000/9000) |
| **Storage** | SSD with your own dump of the supported Xbox Series build (`v1.0.2.1`, containing `game_scarlett_master.exe`) | Fast NVMe SSD with **40+ GB free** for shader/DirectStorage cache & pagefile |

### Run With Prebuilt `victory.exe`

1. Download `victory.exe` from the **[latest release](https://github.com/MahanYTT/VIctory-MA/releases/latest)** and place it beside `game_scarlett_master.exe` in your game dump folder.
2. *(NVIDIA users, one-time)* Raise NVIDIA's driver shader heap from the `512 MiB` default to `2048 MiB` to prevent `0x887A0005` device removals on large shader caches — either live inside **F10 → Display → NVIDIA Shader Heap** (triggers a one-time Administrator prompt) or once from an Administrator PowerShell:
   ```powershell
   .\victory.exe nv-profile --mb 2048
   ```
3. Double-click `victory.exe` (or run `.\victory.exe play`). If Windows SmartScreen warns on an unsigned binary, choose **More info → Run anyway**.

Required external runtimes (**Microsoft D3D12 Agility SDK 1.620.2**, **NVIDIA Streamline / DLSS**, **AMD FidelityFX**, and **VISE v1.2.6**) are fetched automatically on demand and verified before use. Pass `--no-auto-fetch` or set `VICTORY_NO_AUTO_FETCH=1` to disable auto-fetching.

<details>
<summary><strong>Optional setup: relocate cache/saves, multi-GPU selection &amp; BIOS tuning</strong></summary>

#### Move Cache, Logs &amp; Save Storage to Another Drive
Settings, saves, shader/DirectStorage caches, logs, VISE, and fetched SDKs default to `%LOCALAPPDATA%\victory`. To relocate them (use an absolute path outside any git repository):
```powershell
setx VICTORY_HOME "E:\VIctory Data"
```
Open a new PowerShell window and run `.\victory.exe config` to verify `cache_dir` and `data_dir`.

#### Pick a Specific GPU (Multi-GPU Systems)
```powershell
$env:VICTORY_ADAPTER = 'RTX 5070 Ti'   # or 'RX 9070 XT', etc.
.\victory.exe play
```

#### Recommended System Tuning
- **Keep GPU drivers current:** Recent NVIDIA GeForce / AMD Adrenalin / Intel Arc drivers fix DXIL compiler crashes, unlock D3D12 `GPU_UPLOAD` heaps, and improve DXR / mesh-shader stability.
- **Enable Resizable BAR + Above 4G Decoding in BIOS:** Unlocks CPU-visible VRAM upload heaps (`GPU_UPLOAD`) on supported GPUs.
- **Enable HAGS (NVIDIA RTX 40/50):** Turn on **Hardware-Accelerated GPU Scheduling** in Windows Graphics Settings for DLSS Frame Generation & Multi-Frame Generation.
- **Maintain Windows commit headroom:** Keep virtual memory on **System managed size** on an SSD with **40+ GB free**, and switch **F10 → Display → Console Model** to **Xbox Series S** (or pass `--series-s`) on 8 GB VRAM / 16 GB RAM rigs.

</details>

---

## GPU, Upscaling & Frame Generation Matrix

| GPU Family | Upscalers | Frame Generation | Max FG Multiplier | Highlights |
| --- | --- | --- | --- | --- |
| **NVIDIA GeForce RTX 50 (Blackwell)** | DLSS SR (`K`), **DLSS Ray Reconstruction (`F`)**, **DLSS 5 Neural Rendering**, FSR 3.1, XeSS | **DLSS FG/MFG** (Streamline), FSR FG, XeSS FG | **2x–4x** (`DLSS`), **2x** (`FSR` / `XeSS`) | Native Streamline MFG, Reflex, experimental Reflex 2 Frame Warp, `2048 MiB` shader heap |
| **NVIDIA GeForce RTX 40 (Ada)** | DLSS SR (`K`), **DLSS Ray Reconstruction (`F`)**, DLSS 5 NR (openNR), FSR 3.1, XeSS | **DLSS FG** (Streamline + optional `get-mfg`), FSR FG, XeSS FG | **2x–4x** (`DLSS`), **2x** (`FSR` / `XeSS`) | Streamline FG with Alt-Tab focus recovery, Reflex & experimental Frame Warp |
| **NVIDIA GeForce RTX 20 / 30 (Turing / Ampere)** | DLSS SR (`K`), **DLSS Ray Reconstruction (`F`)**, DLSS 5 NR (openNR), FSR 3.1, XeSS | **FSR FG**, **XeSS FG** | **2x** (`FSR` / `XeSS`) | Full DLSS SR + RR denoising paired with cross-vendor FSR or XeSS FG |
| **AMD Radeon RX 9000 (RDNA 4)** | **FSR 4** / FSR 3.1, XeSS | **FSR FG**, **XeSS FG** | **2x** (`FSR` / `XeSS`) | FSR 4 upscaling, Wave32/64 & specular/water/DCC stability fixes |
| **AMD Radeon RX 6000 / 7000 (RDNA 2 / 3)** | **FSR 3.1**, XeSS | **FSR FG**, **XeSS FG** | **2x** (`FSR` / `XeSS`) | RDNA 2/3/4 NaN & page-fault guards, `amdxc64` crash guard, 8 GB VRAM headroom tuning |
| **Intel Arc (Alchemist / Battlemage)** | **XeSS**, FSR 3.1 | **XeSS FG** (`2x–4x`), **FSR FG** (`2x`) | **2x–4x** (`XeSS`), **2x** (`FSR`) | Drop `libxess.dll`, `libxess_fg.dll`, and `libxell.dll` into `xess\` beside `victory.exe` |

- **Upscaler Modes (`F10 → Upscaling → Upscaler mode`):** `native` (100% / DLAA), `ultra quality` (77%), `quality` (66.7%), `balanced` (58%), `performance` (50%), `ultra performance` (33.3%).
- **Live Sharpening (`F10 → Upscaling`):** AMD **RCAS** (default) or **CAS** sharpening from `off` to `1.0`.

---

## Key Features

- **Vice Obsidian F10 Settings UI & Telemetry Overlay:** Mouse-, keyboard-, and gamepad-navigable painted F10 menu with live searchless tabs (**Display**, **Upscaling**, **Frames**, **Camera & World**, **Controls**, plus advanced **Quality / Shadows / Textures / Water** tabs), **Console Model** (`Series X` / `Series S`) selector, **NVIDIA Shader Heap** (`512 / 1024 / 2048 MiB`) selector with one-click UAC elevation, and **F3 / F9** painted telemetry cards (Compact Card & Full 4-Graph Studio).
- **Modern Upscaling, Denoising & Frame Generation:** NVIDIA DLSS Super Resolution, **DLSS Ray Reconstruction**, opt-in **DLSS 5 Neural Rendering**, **Streamline DLSS FG / MFG**, **NVIDIA Reflex**, experimental **Reflex 2 Frame Warp**, **AMD FSR 3.1 / FSR 4 + FSR FG**, and **Intel XeSS + XeSS FG / XeLL**.
- **Hardware Ray Tracing & HDR10:** Hooked DXR Tier 1.1 / 1.2 acceleration-structure builder with persistent BLAS packed-index caching, compaction, cross-queue synchronization, and native BT.2020 PQ **HDR10** output.
- **Live World, Camera & Ultrawide Controls:** Adjust **Draw Distance Scale**, **Crowd Density** (`0%–150%`), **Traffic Density** (`0%–150%`), **Frame-Rate Cap**, **Screen Effects** (rain fix, vignette, aim vignette, dark edges, depth of field, heat haze), live **First-Person Camera (`F7`)** with **First-Person FOV**, and native **Ultrawide / 16:10** resolutions (`3440x1440`, `2560x1600`, `3840x2400`, etc.).
- **Native PC Input, DualSense & Advanced Xbox Haptics:** 1:1 raw mouse aiming with live sensitivity hotkeys (`[` / `]`), interactive world-map mouse, keyboard driving, live key rebinding in **F10 → Controls** (`bindings.ini`), DualSense adaptive triggers & USB audio haptics, native 4-motor Xbox Impulse Triggers (`Windows.Gaming.Input`) with `PadHaptics` + trigger-effect tactile synthesis, and dynamic Xbox / PlayStation / Keyboard button prompts.
- **Integrated VISE v1.2.6 Script Extender:** Automatic installation, lifecycle hosting, `.asi` plugin & `.luau` script management (`victory.exe vise ...`), and clean input-capture bridging so mod menus never leak controls into gameplay.

<details>
<summary><strong>Under the hood: GPU, shader translator, VRAM, CPU &amp; DirectStorage engineering</strong></summary>

#### GPU, Descriptor &amp; Command-Path Throughput
- **Deferred Parallel Command Recording &amp; Thin-List Fast Paths:** Multi-threaded command translation (`victory-list-*`), lock-free per-heap `bufobj` seqlock reads, `BYTES_PLACE` sub-16B descriptor packing, multi-table `own_table_cache`, scaled per-list `TransientTableCache` / `BundleRecordCache` / `PromotedStageCache` (`128` sets), and `64`-slot dynamic descriptor batching (`SINGLES_AT_ONCE = 64`) for heavy 10k–26k draw scenes.
- **Zero-GS Indirect Rectangles &amp; Async Compute:** Hardware `RectMode::ExpandTriangles` vertex expansion for tiled lighting, hardware async compute queues, barrier batching/merging, and GPU detiling.
- **Low-Hitch Presentation &amp; Pacing:** Accurate NVIDIA Reflex `SubmitEnd` / `PresentStart` / `PresentEnd` bracketing around final display submission and `IDXGISwapChain::Present`, off-thread NGX feature release (`victory-ngx-release`), pooled 16 MiB `UPLOAD` staging arenas on native Windows (avoiding 320–640 MB VRAM staging bloat), and calm-mode `Spare` scratch retention on roomy GPUs.

#### VRAM &amp; 8 GB GPU Resilience
- **Tiered WDDM Residency Priorities:** Uses cached `ID3D12Device1::SetResidencyPriority` to protect render targets, depth-stencil buffers, frame-gen surfaces, and hot heaps (`Critical` / `Elevated`) while keeping upload/readback pools `Low` and streamed textures `Normal`.
- **D3D12MA TLSF O(1) Allocation &amp; Isolated RT Heaps:** Fast refusal on full sub-allocator lists, dedicated 4 MiB `CardTilesFixed` heaps for persistent RT structures &amp; cached BLAS decoded indices (preventing 128 MiB frame-heap pinning), `poolheap` GI-reset isolation, and automatic 8 GB streaming headroom + thinning recovery.
- **AVX2 Write-Combined Streaming &amp; Overlay Fast Paths:** AVX2 WC mip-copy fast paths, FP16 sRGB LUT &amp; glyph-strip overlay blitting, and refused byte-offset SRV null-view clearing.

#### Shader Translator, Loader, DirectStorage &amp; Audio
- **GFX10 → DXIL Translator:** Open-addressed BDD + growable `ite` memoization, indexed `Readers`, batched `Stop::Retry` SSA structuring, lazy `without_skips`, `dedup_discards`, Wave32 `v_mbcnt` lane masks, and shared water-transmission HLSL replacements.
- **Loader, DirectStorage &amp; Audio:** In-place PE preparation (`prepare_owned`), affinity-aware `logical_cpus`, SIMD audio DSP &amp; `libdeflate` / AVX2 BCPack decompression, persistent DirectStorage decoded cache with `ERROR_SHARING_VIOLATION` relaunch retry, and native `insertq` CPU thunks.

</details>

---

## In-Game Controls & Menus

| Key / Input | Action |
| --- | --- |
| **F10** or **F1** *(Pad: **View + Menu**)* | Open/close the **Vice Obsidian** settings menu (Display, Console Model, NVIDIA Shader Heap, Upscaling, Frame Generation, Reflex, Camera & World, Controls, Quality/Shadows/Textures/Water) |
| **F9** or **F3** | Cycle the painted telemetry overlay (`Off` → `Compact Card` → `Full 4-Graph Studio`) |
| **F7** | Toggle native **First-Person Camera** live on foot and in vehicles |
| **F5** | Toggle **Force On-Foot Mode** (temporarily disables vehicle/aircraft keyboard overrides) |
| **F6** | Toggle manual mouse **cursor unlock / lock** |
| **F8** | Cycle **Vehicle Camera Auto-Center** (`auto` / `off` / `on`) |
| **`[` / `]`** | Decrease / increase 1:1 mouse aim sensitivity live |
| **Alt + Enter** | Toggle borderless fullscreen / windowed mode |

See [docs/controls-and-input.md](docs/controls-and-input.md) for full mouse/keyboard bindings, `bindings.ini` customization, DualSense setup, and gamepad reference.

---

## VISE Script Extender & Mods

VIctory-MA natively integrates **[VISE v1.2.6](https://github.com/letilav0/VISE/releases/tag/v1.2.6)** for `.asi` native plugins and `.luau` scripts (downloaded on demand with SHA-256 verification into `%LOCALAPPDATA%\victory\vise`):

```powershell
.\victory.exe get-vise                         # Install or verify VISE v1.2.6
.\victory.exe vise status                      # Show version, active plugins & scripts
.\victory.exe vise plugins                     # List .asi plugins
.\victory.exe vise scripts                     # List .luau scripts
.\victory.exe vise toggle-plugin vise-console  # Enable/disable a plugin
.\victory.exe vise disable                     # Pause VISE without deleting plugins/scripts
.\victory.exe play --no-vise                   # Launch once without VISE
```

Drop custom `.asi` plugins into `%LOCALAPPDATA%\victory\vise\plugins\` and `.luau` scripts into `%LOCALAPPDATA%\victory\vise\scripts\`.

---

## CLI Commands

| Command | Purpose |
| --- | --- |
| `victory.exe` / `victory.exe play [EXE]` | Launch the title with automatic game discovery, runtime setup, and VISE hosting (`--series-s`, `--res`, `--dlss`, `--upscaler`, `--fg-type`, `--framegen`, `--fps`, `--no-vise`, `--no-auto-fetch`) |
| `victory.exe run <exe> --execute` | Run with explicit low-level options (`--console series-s\|series-x`, `--card-budget <MB>`, `--stream-budget <MB>`) |
| `victory.exe nv-profile [--status \| --mb 512\|1024\|2048 \| --remove]` | Inspect, set, or reset NVIDIA's driver shader heap (`0x001ABC0F`; Admin required to write; alias `nvprofile`) |
| `victory.exe get-dlss` / `get-fsr` / `get-d3d12` / `get-mfg` / `get-vise` | Download and verify NVIDIA DLSS/Streamline, AMD FSR 3/4, D3D12 Agility SDK 1.620.2, MFG Unlocker, or VISE v1.2.6 |
| `victory.exe vise <status\|install\|enable\|disable\|plugins\|scripts\|toggle-plugin\|toggle-script\|uninstall>` | Manage the integrated VISE v1.2.6 runtime, `.asi` plugins, and `.luau` scripts |
| `victory.exe prepare-shaders` / `preload` | Pre-warm the gameplay shader cache offline using the host device's exact cache key |
| `victory.exe clear-shaders` | Clear cached translated shaders and compiled D3D12 pipeline blobs |
| `victory.exe config` | Print resolved `game_dir`, `cache_dir`, and `data_dir` paths |
| `victory.exe inspect` / `census` / `translate` / `shader-info` | PE inspection, Xbox API import census, and offline shader translation diagnostics |

---

## Building From Source

Install [Rust](https://rustup.rs) (pinned in `rust-toolchain.toml`) and [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/) with **Desktop development with C++**, then run in PowerShell:

```powershell
git clone https://github.com/MahanYTT/VIctory-MA.git
cd VIctory-MA
$env:RUSTFLAGS = "-C target-cpu=x86-64-v3"
cargo build --release --locked --target x86_64-pc-windows-msvc -p victory
```

The compiled executable is written to `target\x86_64-pc-windows-msvc\release\victory.exe`.

<details>
<summary><strong>Contributor &amp; CI checks</strong></summary>

```powershell
cargo clippy --workspace --all-targets --target x86_64-pc-windows-msvc --locked -- -D warnings
cargo clippy --workspace --all-targets --all-features --target x86_64-pc-windows-msvc --locked -- -D warnings
cargo test --workspace --lib --bins --tests --target x86_64-pc-windows-msvc --locked
```

Do **not** run `cargo fmt` to avoid unrelated formatting diff churn (see [AGENTS.md](AGENTS.md)).

</details>

---

## Known Limitations

- **NVIDIA shader heap (`512 MiB` default):** Running on NVIDIA without raising `0x001ABC0F` to `2048 MiB` can trigger `0x887A0005` device removals once large pipeline sets load. Set **F10 → Display → NVIDIA Shader Heap** to **2048 MiB** (or run `victory.exe nv-profile --mb 2048` as Administrator) and restart.
- **8 GB VRAM cards (AMD & NVIDIA):** Switch **F10 → Display → Console Model** to **Xbox Series S** (or pass `--series-s`) and lower **Texture Detail** / **Crowd & Traffic Density** in F10 if VRAM approaches budget.
- **Focus requirement for Frame Generation:** Generated frames pause while Alt-Tabbed; Streamline DLSS-G automatically re-arms when the game window regains focus.
- **Resizable BAR recommended:** Enabling ReBAR + Above 4G Decoding in BIOS unlocks D3D12 `GPU_UPLOAD` heaps for supported allocations.

---

## Reporting Issues

Check [docs/troubleshooting-and-crashes.md](docs/troubleshooting-and-crashes.md) and [docs/windows-memory.md](docs/windows-memory.md) first. When opening an issue on [VIctory-MA Issues](https://github.com/MahanYTT/VIctory-MA/issues), attach your latest log from `%LOCALAPPDATA%\victory\logs\` (reviewing for personal paths first) along with your **CPU**, **GPU & driver version**, **RAM**, **Windows version**, and **release version** (`victory.exe --version`).

---

## Documentation

| Guide | Topic |
| --- | --- |
| [docs/architecture.md](docs/architecture.md) | Loader, HLE, D3D12.X GPU layer, and GFX10→DXIL shader translator overview |
| [docs/frame-generation.md](docs/frame-generation.md) | DLSS FG/MFG, AMD FSR FG, and Intel XeSS FG setup & troubleshooting |
| [docs/dlss.md](docs/dlss.md) | NVIDIA Streamline, DLSS Super Resolution, Ray Reconstruction, Reflex, and upscaler switches |
| [docs/fork-ray-tracing.md](docs/fork-ray-tracing.md) | Host DXR Tier 1.1 / 1.2 ray tracing architecture and tuning |
| [docs/recommended-settings.md](docs/recommended-settings.md) | Hardware-matched NVIDIA & AMD configuration guidance |
| [docs/controls-and-input.md](docs/controls-and-input.md) | Native mouse/keyboard, world map, DualSense triggers/haptics, and `bindings.ini` |
| [docs/environment-variables.md](docs/environment-variables.md) | `VICTORY_*` environment switch reference |
| [docs/troubleshooting-and-crashes.md](docs/troubleshooting-and-crashes.md) | Common startup, driver, GPU hang, and crash-address diagnostics |
| [docs/windows-memory.md](docs/windows-memory.md) | Commit headroom, pagefile sizing, and 8 GB VRAM / 16–32 GB RAM tuning |
| [docs/weather.md](docs/weather.md) | Rain / weather fix hook details |
| [docs/linux-proton.md](docs/linux-proton.md) | Experimental Linux cross-build (`cargo xwin`) and Proton guide |
| [docs/asset-policy.md](docs/asset-policy.md) | Strict zero-game-asset repository policy |

---

## Star History

<a href="https://www.star-history.com/?repos=mahanytt%2Fvictory-ma&type=date&legend=bottom-right">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=mahanytt/victory-ma&type=date&theme=dark&legend=bottom-right" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=mahanytt/victory-ma&type=date&theme=light&legend=bottom-right" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=mahanytt/victory-ma&type=date&theme=dark&legend=bottom-right" />
 </picture>
</a>

---

## License

Licensed under **GPL-3.0-or-later**. See [LICENSE](LICENSE). The single non-covered binary table file (`crates/victory-formats/src/bcpack-tables.bin`) is documented in [docs/asset-policy.md](docs/asset-policy.md).
