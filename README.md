<div align="center">

# VIctory-MA

**Native x86-64 Xbox Series X|S Compatibility Layer for Windows — Built for AMD & NVIDIA GPUs**

[![Downloads](https://img.shields.io/github/downloads/MahanYTT/VIctory-MA/total?style=for-the-badge&color=16a34a)](https://github.com/MahanYTT/VIctory-MA/releases)
[![Latest Release](https://img.shields.io/github/v/release/MahanYTT/VIctory-MA?style=for-the-badge&color=2563eb)](https://github.com/MahanYTT/VIctory-MA/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/MahanYTT/VIctory-MA/ci.yml?branch=main&style=for-the-badge&label=CI)](https://github.com/MahanYTT/VIctory-MA/actions/workflows/ci.yml)
[![GPUs](https://img.shields.io/badge/GPUs-AMD%20%26%20NVIDIA%20DX12%20SM%206.6-76b900?style=for-the-badge)](https://github.com/MahanYTT/VIctory-MA)
[![Platform](https://img.shields.io/badge/Windows-10%20%2F%2011%20x64-0078d4?style=for-the-badge)](https://github.com/MahanYTT/VIctory-MA)
[![License](https://img.shields.io/badge/License-GPL--3.0--or--later-orange?style=for-the-badge)](LICENSE)

*Maintained by [MahanYTT](https://github.com/MahanYTT) · Full native support for both **AMD Radeon (RX 6000 / 7000 / 9000)** and **NVIDIA GeForce (RTX 20 / 30 / 40 / 50)***

[Quick Start](#quick-start) · [AMD & NVIDIA Support](#amd--nvidia-gpu--frame-generation-matrix) · [Key Features](#key-features) · [Controls & F10 Menu](#in-game-controls--menus) · [CLI Commands](#cli-commands) · [Build From Source](#building-from-source) · [Docs](#documentation)

</div>

---

**VIctory-MA** runs a supported Xbox Series X|S title's **own x86-64 executable natively on Windows** with no CPU emulation. It maps the executable directly into the host process, translates Xbox D3D12.X calls to PC DirectX 12, recompiles RDNA2 (GFX10) shaders to PC DXIL on the fly, and delivers first-class **AMD** and **NVIDIA** graphics features:

- **NVIDIA GeForce (RTX 20 / 30 / 40 / 50):** DLSS Super Resolution (presets `J`/`K`/`L`/`M`, Ultra Quality, Native/DLAA), NVIDIA Reflex, Streamline **DLSS Frame Generation & Multi-Frame Generation (2x–6x)** including a built-in **RTX 40 (Ada) MFG unlocker**, automatic NVIDIA SDK fetching, and built-in `victory nv-profile` shader-heap management.
- **AMD Radeon (RX 6000 / 7000 / 9000):** AMD FidelityFX **FSR 3.1 & FSR 4** Super Resolution, **FSR Frame Generation (2x)** with provider selection & fallback, automatic AMD FidelityFX SDK fetching, AMD root-signature user-data hoisting, Wave32/64 shader & reflection fixes, and an in-process `amdxc64.dll` compiler crash guard.
- **All DirectX 12 SM 6.6 GPUs:** Built-in **MVFG (2x–6x)** motion-vector frame generation (no external SDK required), opt-in **DittoSR**, **Host Ray Tracing (Tier 1.1 / 1.2)**, **HDR10** output, live **Crowd/Traffic Density**, **LOD**, **FOV**, **Weather Fix**, and **Screen Effects** controls, plus native 1:1 mouse/keyboard & DualSense adaptive triggers/haptics.

> **Asset & Legal Policy:** This repository and its releases contain **no game files, executables, shaders, or assets**, and no proprietary NVIDIA or AMD SDK binaries. You must supply your own legally obtained dump of the supported Xbox Series build (`v1.0.2.1`). This project is not affiliated with or endorsed by the title's developer/publisher, Microsoft, NVIDIA, or AMD. See [docs/asset-policy.md](docs/asset-policy.md).

---

## Table of Contents

- [Quick Start](#quick-start)
- [Recommended Setup Checklist](#recommended-setup-checklist)
- [AMD & NVIDIA GPU & Frame Generation Matrix](#amd--nvidia-gpu--frame-generation-matrix)
- [Key Features](#key-features)
- [In-Game Controls & Menus](#in-game-controls--menus)
- [CLI Commands](#cli-commands)
- [Building From Source](#building-from-source)
- [Known Limitations](#known-limitations)
- [Reporting Issues](#reporting-issues)
- [Documentation](#documentation)
- [License](#license)

---

## Quick Start

### System Requirements

| Component | Minimum / Baseline | Recommended |
| --- | --- | --- |
| **OS** | Windows 10 1909+ x64 (Agility SDK auto-fetched) | Windows 11 x64 |
| **CPU** | x86-64 with AVX2 (Intel SSE4a `insertq` / `clzero` / `clwb` handled automatically) | 8+ cores, strong single-thread performance |
| **RAM** | 16 GB (use **Series S** profile + SSD pagefile) | **32 GB+** (with System Managed or 32 GB+ SSD pagefile) |
| **GPU** | DirectX 12 **SM 6.6** + **Mesh Shaders (`D3D12_OPTIONS7`)** — **AMD RX 6000+** or **NVIDIA RTX 20+** | 12–16 GB+ VRAM with **Resizable BAR enabled** (AMD RX 6000/7000/9000 or NVIDIA RTX 40/50) |
| **Storage** | SSD with your own dump of supported Xbox Series build (`v1.0.2.1`, containing `game_scarlett_master.exe`) | Fast NVMe SSD with **40+ GB free** for shader cache & pagefile |

### Run With Prebuilt `victory.exe` (No Build Required)

1. Download `victory.exe` from the **[latest VIctory-MA release](https://github.com/MahanYTT/VIctory-MA/releases/latest)**.
2. Place `victory.exe` beside `game_scarlett_master.exe` in your game dump folder.
3. *(NVIDIA users, once)* Raise NVIDIA's driver shader heap from `512 MiB` to `2,048 MiB` (auto-applied if launched elevated, or run once from an Administrator PowerShell prompt):
   ```powershell
   .\victory.exe nv-profile --mb 2048
   ```
   *(Check anytime with `.\victory.exe nv-profile --status`; revert with `.\victory.exe nv-profile --remove`.)*
4. *(Optional)* Inspect or apply hardware-matched settings for your exact AMD or NVIDIA GPU, RAM, CPU, and display:
   ```powershell
   .\victory.exe recommend
   .\victory.exe recommend --apply
   ```
5. Double-click `victory.exe` (if Windows SmartScreen warns on an unsigned binary: **More info -> Run anyway**).
6. Required vendor runtimes (**NVIDIA Streamline/DLSS**, **AMD FidelityFX**, and **Microsoft D3D12 Agility SDK** on Windows 10) are fetched automatically on demand and verified against vendor Authenticode signatures (set `VICTORY_NO_AUTO_FETCH=1` to disable auto-fetching).

### Moving Cache & Save Storage to Another Drive

Settings, saves, shader caches, logs, and fetched SDKs default to `%LOCALAPPDATA%\victory`. To move them:

```powershell
setx VICTORY_HOME "E:\VIctory Data"
```

Open a new PowerShell window and run `.\victory.exe config` to verify `cache_dir` and `data_dir`. Always use an absolute path outside any git repository.

### Picking a Specific GPU (Multi-GPU Systems)

```powershell
$env:VICTORY_ADAPTER = 'RX 9070 XT'   # or 'RTX 4070 Ti', etc.
.\victory.exe
```

---

## Recommended Setup Checklist

1. **Stay on current AMD Adrenalin or NVIDIA GeForce drivers**: Recent drivers prevent DXIL compiler crashes (`0x8007000E` / `nvgpucomp64.dll`), unlock D3D12 `GPU_UPLOAD` heaps, and improve RT/mesh-shader stability.
2. **Enable Resizable BAR + Above 4G Decoding in BIOS**: Enables CPU-visible VRAM upload heaps (`card memory the CPU maps supported=true`), significantly cutting per-frame staging copy overhead on both AMD and NVIDIA.
3. **NVIDIA shader heap (`victory.exe nv-profile --mb 2048`) & HAGS**: Prevents `0x887A0005` shader-heap exhaustion on NVIDIA. Enable **Hardware-Accelerated GPU Scheduling (HAGS)** in Windows Graphics Settings for DLSS Frame Generation on RTX 40/50.
4. **Windows commit headroom**: Keep Windows virtual memory on **System managed size** on an SSD with **40+ GB free** (or **32,768 MB+**) and use the **Series S** profile on 16 GB RAM or 8 GB VRAM cards.

---

## AMD & NVIDIA GPU & Frame Generation Matrix

VIctory-MA natively supports **both AMD and NVIDIA** upscalers and frame generators alongside universal built-in **MVFG** and opt-in **DittoSR**:

| GPU Family | Upscalers | Frame Generation Backends | Max FG Multiplier | Notes |
| --- | --- | --- | --- | --- |
| **NVIDIA GeForce RTX 50 (Blackwell)** | DLSS SR (`J`/`K`/`L`/`M`), FSR 3.1, DittoSR | `DLSS` (Streamline), `FSR`, `MVFG`, `DittoSR` | **2x–6x** (`DLSS` / `MVFG`), **2x** (`FSR` / `DittoSR`) | Native Streamline MFG + Reflex; HAGS required |
| **NVIDIA GeForce RTX 40 (Ada)** | DLSS SR (`J`/`K`/`L`/`M`), FSR 3.1, DittoSR | `DLSS` (Streamline / NGX), `FSR`, `MVFG`, `DittoSR` | **2x–6x** (`DLSS` w/ built-in Ada MFG unlocker, `MVFG`), **2x** (`FSR` / `DittoSR`) | Pre-Streamline `nvngx_dlssg.dll` pin & unlock with automatic stepdown |
| **NVIDIA GeForce RTX 20 / 30 (Turing / Ampere)** | DLSS SR (`J`/`K`/`L`/`M`), FSR 3.1, DittoSR | `FSR`, `MVFG`, `DittoSR` | **2x–6x** (`MVFG`), **2x** (`FSR` / `DittoSR`) | Hardware DLSS FG requires RTX 40/50; use MVFG or FSR FG with DLSS SR |
| **AMD Radeon RX 9000 (RDNA 4)** | **FSR 4** / FSR 3.1, DittoSR | `FSR`, `MVFG`, `DittoSR` | **2x** (`FSR` / `DittoSR`), **2x–6x** (`MVFG`) | FSR 4 upscaling, Wave32/64 & glass-prepass stability fixes |
| **AMD Radeon RX 6000 / 7000 (RDNA 2 / 3)** | **FSR 3.1**, DittoSR | `FSR`, `MVFG`, `DittoSR` | **2x** (`FSR` / `DittoSR`), **2x–6x** (`MVFG`) | Root-signature SGPR hoisting, `amdxc64` crash guard, 8 GB alias-pool priority |
| **Other DX12 SM 6.6 GPUs** | FSR 3.1, DittoSR | `FSR`, `MVFG`, `DittoSR` | **2x** (`FSR` / `DittoSR`), **2x–6x** (`MVFG`) | Built-in MVFG requires zero external SDKs |

- **Upscaler Modes (`F10 -> Picture -> Upscaler mode`):** `native` (1.0 / DLAA / Native AA, Series X), `ultra quality` (0.77), `quality` (0.667), `balanced` (0.58), `performance` (0.50), `ultra performance` (0.333).
- **MVFG (`frame_generator = mvfg`):** Built-in motion-vector + depth frame generator (`2x–6x`) with HUD re-composition that works on **both AMD and NVIDIA** with zero external DLLs.
- **DittoSR (`dittosr\amd_fidelityfx_dx12.dll`):** Opt-in drop-in FidelityFX runtime beside `victory.exe` (or via `VICTORY_DITTOSR_PATH`).

---

## Key Features

### NVIDIA-Specific Engineering
- **Pre-Streamline Ada (RTX 40) MFG Unlocker & Stepdown:** Pins `nvngx_dlssg.dll` and unlocks `ngx_mfg_gate` before `slSetD3DDevice`, with descending `stepdown_candidates` (`native_most -> 4x -> 3x -> 2x`) and automatic Alt-Tab focus re-arming so DLSS-G recovers cleanly after DWM occlusion.
- **NVIDIA Mesh-Shader User-Data Fix (`USER_ZERO`):** Prevents black or flashing mesh-shader objects across RTX 20–50 drivers (`VICTORY_NVIDIA_USER_ZERO=0` provides an escape hatch for older drivers).
- **Driver Shader Heap & Low Latency:** Built-in `victory nv-profile` manages `0x001ABC0F` (`1024` / `2048 MiB`), auto-installs when elevated, and pairs with NVIDIA Reflex + closed-loop midframe 2x FG pacing.
- **Opt-In NVAPI CPU-Visible VRAM (`VICTORY_CVV=1`):** Enables direct CPU-mapped VRAM via NVAPI when D3D12 `GPU_UPLOAD` is unavailable on ReBAR-enabled NVIDIA systems.

### AMD-Specific Engineering
- **AMD FidelityFX FSR 3.1 / FSR 4 & FSR FG:** Full FidelityFX loader integration with `VICTORY_FSR_FG_VERSION` provider pinning, automatic fallback to older offered providers, and clean FSR 2x frame generation.
- **AMD Root-Signature Optimization:** Hoists per-stage user-data root constants ahead of root views (keeping hot constants in AMD user-data SGPRs) and denies unused graphics stages.
- **RDNA 2 / 3 / 4 Stability:** In-process `amdxc64.dll` VEH compiler crash guard with fingerprint-versioned `warm-bad.txt` quarantine, breakable-glass prepass workaround, SSR reflection & Wave32 tiled-shadow fixes, and `< 10 GiB` shared alias-pool residency prioritization (`Priority::Critical`) for 8 GB cards.

### Cross-Vendor GPU, Ray Tracing & CPU Performance
- **Host Ray Tracing (Tier 1.1 / 1.2):** Hooked BVH builder with per-batch scratch/destination UAV barriers, `CopyRaytracingAccelerationStructure` pre-copy UAV barriers, cross-queue `rt_read`/`rt_write` ordering, `PERFORM_UPDATE` compatibility checks, and zero-syscall `rt::read` / `bvh::arena_entry` paths.
- **AVX2 In-Place Memory & Submission Fast Paths:** 128-byte unrolled AVX2 `safecopy` with VEH backstop, zero-alloc frame-heap flip scratch reuse, lock-free `DONE_WAITERS`, and `0xFFFF`-page alias pool capacity (preventing 4K Ultra alias-pool overflows).
- **Commit-Safe Pipeline Compilation & Native CPU Thunks:** Throttles bulk compile workers when Windows commit headroom dips below `4 GiB` (resuming above `6 GiB`), deduplicates cold-compile shaders across workers, dumps stall stacks at `20 s` before the `30 s` watchdog, and patches Intel-missing SSE4a `insertq` instructions to native executable thunks.
- **Audio & Scheduling Stability:** Preserves `THREAD_PRIORITY_TIME_CRITICAL` for the title's real-time audio mixer on `<= 12T` CPUs while clamping non-realtime Xbox workers, keeps `dstorage` decompression at `BELOW_NORMAL`, inhibits Windows display sleep/screensavers during play, and exits cleanly if the window handle is destroyed externally.

### Live World Controls, Input & Localization
- **Live F10 Settings & Hooks:** Adjust **Crowd Density** (`0%–150%`), **Traffic Density** (`0%–150%`), **LOD Scale**, **Frame-Rate Cap** (`20/30/40/60/120/unlimited`), **FOV** (4 gameplay camera views), **Screen Effects** (vignette, film grain, lens flares), **Weather Fix**, **HDR10** (paper white & peak nits), and **First-Person Camera** (`F5`).
- **Native PC Input & DualSense:** 1:1 raw mouse aiming, interactive world-map mouse (pan/zoom/click), keyboard driving, PlayStation DualSense adaptive triggers & PadHaptics, and live dynamic button prompts (auto-switching between Keyboard, PlayStation, and Xbox icons).
- **11 Built-In UI Languages:** `en`, `de`, `fr`, `es`, `pl`, `pt-BR`, `ru`, `tr`, `it`, `zh-CN`, and `zh-TW`.

---

## In-Game Controls & Menus

| Key | Action |
| --- | --- |
| **F10** | Open/close the in-game settings menu (Picture, Upscaler, Frame Generation, Ray Tracing, Crowd/Traffic Density, LOD, FOV, Screen Effects, Weather Fix, Audio, Controls, Language, and System). |
| **F9 / F3** | Cycle the painted performance telemetry overlay (`Small` compact pill -> `Medium` full telemetry + rolling sparklines -> `Off`). |
| **F8** | Cycle vehicle camera auto-center mode (`auto` / `off` / `on`). |
| **F5** | Toggle the title's native first-person view live on foot and in vehicles. |
| **Alt + Enter** | Toggle borderless fullscreen / windowed mode. |

See [docs/controls-and-input.md](docs/controls-and-input.md) for the full mouse/keyboard bindings, `controls.ini` customization, DualSense setup, and gamepad reference.

---

## CLI Commands

| Command | Purpose |
| --- | --- |
| `victory.exe` | Launch the game using your saved settings and auto-detected dump folder |
| `victory.exe run <exe> --execute` | Run with explicit options (`--console series-s\|series-x`, `--card-budget <MB>`, `--stream-budget <MB>`) |
| `victory.exe recommend [--apply]` | Show or apply recommended settings tailored to your AMD/NVIDIA GPU, RAM, CPU, and display |
| `victory.exe nv-profile [--mb 1024\|2048 \| --status \| --remove]` | Inspect or configure NVIDIA's driver shader heap (`0x001ABC0F`; Admin required to write) |
| `victory.exe startup-report [--log FILE]` | Print startup milestone timings from a play log without launching the game |
| `victory.exe zip-logs` | Bundle recent logs and settings into a ZIP for issue reports (review before sharing) |
| `victory.exe config` | Print resolved `game_dir`, `cache_dir`, and `data_dir` paths |
| `victory.exe warm` / `translate` / `census` | Offline shader cache warming, shader translation check, and import census |

---

## Building From Source

Install [Rust](https://rustup.rs) (pinned in `rust-toolchain.toml`) and [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/) with **Desktop development with C++**, then run in PowerShell:

```powershell
git clone https://github.com/MahanYTT/VIctory-MA
cd VIctory-MA
cargo build --release --locked --target x86_64-pc-windows-msvc -p victory
```

The compiled executable is written to `target\x86_64-pc-windows-msvc\release\victory.exe`.

> **Contributor / CI checks:**
> ```powershell
> cargo clippy --workspace --all-targets --target x86_64-pc-windows-msvc --locked -- -D warnings
> cargo clippy --workspace --all-targets --all-features --target x86_64-pc-windows-msvc --locked -- -D warnings
> cargo test --workspace --target x86_64-pc-windows-msvc --locked
> cargo xtask policy
> ```
> Do **not** run `cargo fmt` (see [AGENTS.md](AGENTS.md)).

---

## Known Limitations

- **Older NVIDIA drivers & cold shader compilation:** Outdated NVIDIA drivers can fault inside `nvgpucomp64.dll` (`0x8007000E`) when compiling fresh DXIL shaders. Update to a current GeForce driver first; if needed temporarily, try `VICTORY_PIPELINE_WORKERS=2`, `victory.exe nv-profile --mb 1024`, or `VICTORY_NVIDIA_USER_ZERO=0`.
- **8 GB VRAM cards (AMD & NVIDIA):** Use the **Series S** console profile and lower **Texture Detail** / **Crowd & Traffic Density** in F10 if VRAM approaches budget, especially at 1440p with Ray Tracing and Frame Generation enabled.
- **Focus requirement for Frame Generation:** Generated frames pause while Alt-Tabbed; Streamline DLSS-G automatically re-arms when the game window regains focus.
- **Resizable BAR strongly recommended:** Running with ReBAR disabled in BIOS disables CPU-mapped VRAM upload heaps (`GPU_UPLOAD`) on both AMD and NVIDIA.

---

## Reporting Issues

Check [docs/troubleshooting-and-crashes.md](docs/troubleshooting-and-crashes.md) and [docs/windows-memory.md](docs/windows-memory.md) first. When opening an issue on [VIctory-MA Issues](https://github.com/MahanYTT/VIctory-MA/issues), run `victory.exe zip-logs` (reviewing the bundle for personal paths before uploading) and include your **CPU**, **AMD/NVIDIA GPU & driver version**, **RAM**, **Windows version**, and **release version** (`victory.exe --version`).

---

## Documentation

| Guide | Topic |
| --- | --- |
| [docs/architecture.md](docs/architecture.md) | Loader, HLE, D3D12.X GPU layer, and GFX10->DXIL shader translator overview |
| [docs/frame-generation.md](docs/frame-generation.md) | DLSS FG/MFG, AMD FSR FG, MVFG, and DittoSR setup & troubleshooting |
| [docs/dlss.md](docs/dlss.md) | NVIDIA Streamline, DLSS Super Resolution, Reflex, and upscaler switches |
| [docs/recommended-settings.md](docs/recommended-settings.md) | Hardware-matched AMD & NVIDIA configuration guidance (`victory recommend`) |
| [docs/controls-and-input.md](docs/controls-and-input.md) | Native mouse/keyboard, world map, DualSense triggers/haptics, and `controls.ini` |
| [docs/environment-variables.md](docs/environment-variables.md) | Complete `VICTORY_*` switch reference |
| [docs/troubleshooting-and-crashes.md](docs/troubleshooting-and-crashes.md) | Common startup, driver, GPU hang, and crash-address diagnostics |
| [docs/windows-memory.md](docs/windows-memory.md) | Commit headroom, pagefile sizing, and 8 GB VRAM / 16–32 GB RAM tuning |
| [docs/weather.md](docs/weather.md) | Weather fix hook details |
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
