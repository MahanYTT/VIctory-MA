<div align="center">

# VIctory-MA

**Native x86-64 Xbox Series X|S Compatibility Layer for Windows — Performance, Frame Generation & Stability Edition**

[![Downloads](https://img.shields.io/github/downloads/MahanYTT/VIctory-MA/total?style=for-the-badge&color=16a34a)](https://github.com/MahanYTT/VIctory-MA/releases)
[![Latest Release](https://img.shields.io/github/v/release/MahanYTT/VIctory-MA?style=for-the-badge&color=2563eb)](https://github.com/MahanYTT/VIctory-MA/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/MahanYTT/VIctory-MA/ci.yml?branch=main&style=for-the-badge&label=CI)](https://github.com/MahanYTT/VIctory-MA/actions/workflows/ci.yml)
[![Platform](https://img.shields.io/badge/Windows-10%20%2F%2011%20x64-0078d4?style=for-the-badge)](https://github.com/MahanYTT/VIctory-MA)
[![License](https://img.shields.io/badge/License-GPL--3.0--or--later-orange?style=for-the-badge)](LICENSE)

*Maintained by [MahanYTT](https://github.com/MahanYTT) · Forked from [trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA) · Built on [foxhound](https://github.com/readmet3xt-lab/foxhound) & [VIctory](https://github.com/Marvisak/VIctory)*

[Quick Start](#quick-start) · [What VIctory-MA Adds](#what-victory-ma-adds) · [Frame Generation](#frame-generation-support) · [Controls & F1 Menu](#in-game-controls--menus) · [Build From Source](#building-from-source) · [Docs](#documentation) · [Credits](#credits)

</div>

---

**VIctory-MA** runs a supported Xbox Series X|S title's **own x86-64 executable natively on Windows** — no CPU emulation. It maps the title image directly into the host process, translates Xbox D3D12.X calls to PC DirectX 12, recompiles RDNA2 (GFX10) shaders to PC DXIL on the fly, and layers on **NVIDIA DLSS Super Resolution**, **DLSS Frame Generation / Multi Frame Generation (2x–6x)** via NVIDIA Streamline, **AMD FSR 3 / experimental FSR 4 Frame Generation**, native 1:1 mouse/keyboard & DualSense support, an in-game **F1 settings menu**, and a live **F3 telemetry panel**.

> **Asset & Legal Policy:** This repository and its releases contain **no game files, executables, shaders, or assets**, and no proprietary NVIDIA or AMD SDK binaries. You must supply your own legally obtained dump of the supported Xbox Series build (`v1.0.2.1`). This project is not affiliated with or endorsed by the title's developer/publisher, Microsoft, NVIDIA, or AMD. See [docs/asset-policy.md](docs/asset-policy.md).

---

## Table of Contents

- [What VIctory-MA Adds](#what-victory-ma-adds)
- [Frame Generation Support](#frame-generation-support)
- [Quick Start](#quick-start)
- [In-Game Controls & Menus](#in-game-controls--menus)
- [Building From Source & Launcher Options](#building-from-source)
- [Steam & Controller Setup](#starting-through-steam)
- [Known Limitations](#known-limitations)
- [Reporting Issues](#reporting-issues)
- [Documentation](#documentation)
- [Credits](#credits)
- [Star History](#star-history)
- [License](#license)

---

## What VIctory-MA Adds

VIctory-MA tracks upstream [VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA) and layers performance engineering, memory/VRAM tuning, and stability fixes measured on live RTX hardware:

### Performance & Frame Pacing
- **Lock-free parallel refresh sifting (`VICTORY_FRONT_SIFT`, `VICTORY_FLUSH_SIFT`)**: Snapshots write-watch `ahead` ranges once per flush and sifts unchanged buffers lock-free across worker threads before `watch::ask_ahead`, cutting per-frame `JOURNAL` lock contention on thousands of buffer checks.
- **Non-blocking idle sweeps (`VICTORY_SWEEP_AHEAD`)**: Retires idle host buffers and textures asynchronously instead of stalling the GPU pipeline with full synchronous drains every 1.5–15 seconds.
- **Budget-aware Frame Generation VRAM headroom**: Uses fixed MiB headroom for automatic `VICTORY_FRAMEGEN_ROOM_RESERVE` instead of pinning 12–24 GB GPUs to a flat 80% ceiling (preserving conservative floors on 8 GB cards while freeing ~1.4 GB+ on 16 GB cards to stop texture eviction thrashing).
- **Coalesced `card_steps` staging copies (`VICTORY_CARD_STEPS_JOIN=256`)**: Merges adjacent constant-buffer ring copies into fewer `CopyBufferRegion` calls, with automatic fallback to `0` if staging would overflow.

### Stability & Rendering Fixes
- **Zero dropped draws on dynamic descriptor pressure**: Unparks `SharedTables` after every in-flight landing inside `dynamic_or_reclaim_with` and checks `SharedTables::find_same` before waiting, preventing descriptor fragmentation drops.
- **Transient `E_OUTOFMEMORY` shader recovery**: Trims spare GPU chunks on `0x8007000e` pipeline creation failures and defers retries via `memguard` instead of permanently blacklisting compute pipelines for the whole run.
- **DLSS Frame Generation resilience**: Keeps Frame Generation active during 3D gameplay when in-world Bink videos play, prevents duplicate Streamline `FrameToken`s, fixes zero-extent tag warnings (`dlfgPresent.cpp:421`), and scrubs HDR NaN flashbangs (`VICTORY_NAN_SCRUB`).
- **Clean F1 menu restarts & cold-compile safety**: Deferred `Wait-Process` PowerShell `-EncodedCommand` restarts (safe with spaces and typographic quotes), 300s watchdog timeout for cold shader compiles, Series S 1080p/DLAA GPU pool sizing, and AMD RDNA4 DXIL raw-buffer pipeline crash workaround ([#3](https://github.com/MahanYTT/VIctory-MA/pull/3)).
- **CalVer releases (`vYYYY.MM.DD-ma.N`)**: Incrementing build versions embedded into both `victory.exe --version` and the F3 stats overlay without churning `Cargo.lock` or invalidating your shader cache.

<details>
<summary><strong>Upstream VIctory-NVIDIA & foxhound foundation included in this tree</strong></summary>

- **Series X at native 2560x1440** (or 1080p→1440p / 4K) and **Series S** profiles (with two-plane UI composition and movable faces).
- **DLSS Super Resolution** (with selectable models `J`/`K`/`L`/`M`/`auto`) and **DLSS Frame Generation / Multi Frame Generation (2x–6x)**, switchable live in-game once armed.
- **AMD FSR 3 Frame Generation (2x)** and **experimental PC FSR 4** (`--fg-type fsr4`).
- **In-game F1 settings menu** (live toggles, controller navigation, key rebinding, save export/import, live Gray Shadow Lift) and **F3 telemetry panel** (FPS, FG FPS, GPU/CPU busy time, draws, RAM/VRAM).
- **Lifted 30 FPS cap**, GPU-side memory comparison (`VICTORY_CARD_STEPS`), open-water dark-block fix (`VICTORY_WATER_LIGHT`), indirect lighting & reflection estimates, native 1:1 mouse/keyboard + DualSense/XInput/HID pad support, and Windows sleep/display keep-awake while using a controller.
- See [docs/README-foxhound.md](docs/README-foxhound.md) and [docs/findings.md](docs/findings.md) for the upstream architecture and benchmark history.

</details>

---

## Frame Generation Support

| GPU Family | Supported Frame Generation | Notes & Limits |
| --- | --- | --- |
| **NVIDIA GeForce RTX 50** | **DLSS Frame Generation / MFG** | **2x to 6x** native via Streamline (live switchable in F1) |
| **NVIDIA GeForce RTX 40** | **DLSS Frame Generation** | **2x** native via Streamline |
| **NVIDIA GeForce RTX 20 / 30** | **AMD FSR 3 (2x)** or **[MFG Unlocker](https://github.com/dashdogy/MFG-Unlocker)** | FSR 3 is natively supported (up to **2x**, requires DLSS upscaling on). MFG Unlocker is an optional third-party mod (off by default in **F1 → MFG UNLOCKER**); [DLSS Enabler](https://www.nexusmods.com/site/mods/757) is also documented in [docs/dlss.md](docs/dlss.md) |
| **Other SM 6.6 GPUs (no DLSS)** | **Experimental FSR 4** (`--fg-type fsr4`) / None | Standard FSR 3 requires DLSS upscaling; experimental PC FSR 4 upscales without Streamline (2x SDR max; FSR 4 on RX 9000, FSR 3.1 elsewhere) |

- At startup, the overlay banner and console show which upscaler and frame generator are active (and why if unavailable).
- Switch modes anytime in **F1 → FRAME GEN TYPE** (`AUTO`, `DLSS`, `FSR 3`, `FSR 4 (EXPERIMENTAL)`) and **FRAME GENERATION** (`OFF`, `2X`–`6X`).
- **SDK downloads (on demand, never bundled)**:
  - **NVIDIA Streamline / DLSS (~70 MB)**: Offered once on first launch, or run `victory.exe get-dlss` / `Get-NVIDIA-DLSS.cmd`. Verified against NVIDIA Authenticode signatures.
  - **AMD FidelityFX / FSR 3 & FSR 4 (~85 MB)**: Offered when needed (or with FSR 4 chosen in F1), or run `victory.exe get-fsr` / `Get-AMD-FSR.cmd`. Fetches `amd_fidelityfx_loader_dx12.dll`, `amd_fidelityfx_framegeneration_dx12.dll`, and `amd_fidelityfx_upscaler_dx12.dll` (verified against AMD Authenticode signatures and SHA-256).
  - **Microsoft D3D12 Agility SDK (~22 MB, Windows 10 only)**: Windows 10's inbox D3D12 stops at Shader Model 6.5 while translated shaders require **SM 6.6**; offered automatically on Windows 10, or run `victory.exe get-d3d12` / `Get-D3D12.cmd`. Windows 11 uses its built-in runtime (existing `D3D12\D3D12Core.dll` versions such as 1.618/1.620 are auto-detected).

---

## Quick Start

### Requirements
- **OS**: Windows 10 (1909+ with Agility SDK) or Windows 11 (x64)
- **CPU**: x86-64 with AVX2
- **RAM**: 32 GB+ recommended (see [docs/windows-memory.md](docs/windows-memory.md) for 32 GB RAM / 8 GB VRAM tuning)
- **GPU**: DirectX 12 **Shader Model 6.6** + **Mesh Shaders (`D3D12_OPTIONS7`)** — NVIDIA GeForce RTX 20 series or newer (RTX 40/50 with Hardware-Accelerated GPU Scheduling for DLSS FG); GTX 10 series lacks mesh shader support
- **Storage**: SSD + your own dump of the supported Xbox Series build (`v1.0.2.1`, containing `game_scarlett_master.exe`)

### Run With Prebuilt `victory.exe` (No Build Required)
1. Download `victory.exe` from the **[latest VIctory-MA release](https://github.com/MahanYTT/VIctory-MA/releases/latest)**.
2. Place `victory.exe` beside `game_scarlett_master.exe` in your game dump folder.
3. Double-click `victory.exe` (if Windows SmartScreen warns on an unsigned binary: **More info → Run anyway**).
4. On the first run of a new shader-translator version, `victory.exe` precompiles shaders before entering gameplay so you avoid first-run 14 FPS stutter (cached in `%LOCALAPPDATA%\victory\warmed`).

### Moving Cache & Save Storage to Another Drive
Settings, saves, shader caches, logs, and fetched SDKs default to `%LOCALAPPDATA%\victory`. To move them:

```powershell
setx VICTORY_HOME "E:\VIctory Data"
```

Open a new PowerShell window and run `.\victory.exe config` to confirm the active `cache_dir` and `data_dir`. Always use an absolute path outside any git repository. `VICTORY_CACHE_DIR` and `VICTORY_DATA_DIR` override `[paths]` in `victory.toml`, which in turn override `VICTORY_HOME`.

### Picking a Specific GPU (Multi-GPU Systems)

```powershell
$env:VICTORY_ADAPTER = 'RTX 5070 Ti'
.\victory.exe
```

Matches the first hardware adapter containing the string (case-insensitive). Verify the chosen GPU on the `host device on the card` line in the play log.

---

## In-Game Controls & Menus

| Key | Action |
| --- | --- |
| **F1** | Open/close the settings menu (arrow keys + Enter, or mouse hover/click/scroll; controller nav via `VICTORY_MENU_PAD=menu` or `1` for L3+R3). Configures DLSS, Frame Gen, FPS cap, console profile, Gray Shadow Lift, `VEHICLE AUTO-CENTER`, controls, save export/import, and key bindings. **SAVE AND RESTART NOW** cleanly relaunches and **SAVE AND CLOSE GAME** saves and exits. |
| **F3** | Toggle the live telemetry overlay (FPS, FG FPS, frame times, draws, GPU/CPU busy %, RAM/VRAM). |
| **F8** | Toggle vehicle camera auto-center bypass live (`VICTORY_VEHICLE_AUTO_CENTER=1` or **F1 > VEHICLE AUTO-CENTER** re-enables stock centering). |
| **F9** | Manually toggle mouse cursor capture. |
| **`[` / `]`** | Decrease / increase mouse sensitivity by 15%. |
| **Alt + Enter** | Toggle borderless fullscreen. |

- **Pads**: Xbox (XInput) pads, PlayStation 4 and 5 DualSense/DualShock pads, and generic HID / DirectInput pads (buttons configurable via `victory.exe pads` and `VICTORY_PAD_BUTTONS=`; `VICTORY_GENERIC_PADS=0` / `VICTORY_DUALSENSE=0` disable them).
- **Native 1:1 mouse aiming & keyboard controls** (`VICTORY_NATIVE_MOUSE=1` by default; `=0` falls back to `VICTORY_MOUSE_CAPTURE` / **F1 > MOUSE AND KEYBOARD** with `bindings.ini`). Full reference below.

<details>
<summary><strong>Full Mouse, Keyboard, DualSense, HID Pad & F1 Controller Navigation Reference</strong></summary>

#### Input Modes (`F1 → CONTROLS`)
- **Auto**: Mixed keyboard/mouse and controller input.
- **Prompts follow F1 settings only**: Xbox button prompts by default, keyboard prompts when `CONTROLS` is `KEYBOARD` or `MOUSE AND KEYBOARD` is on (animated hold prompts keep original icons; custom `bindings.ini` keeps gamepad icons).
- **Gamepad**: XInput with native Sony HID fallback when XInput is absent.
- **DualSense (Native)**: Reads DualSense and DualSense Edge over USB or Bluetooth directly, even if a virtual XInput pad is present.

#### Native 1:1 Mouse & Keyboard (`VICTORY_NATIVE_MOUSE=1` default; `=0` uses `bindings.ini`)
- **Camera & UI**: Raw mouse deltas drive 1:1 camera radians with native ADS/zoom scaling and auto-release the cursor in Pause, Map, Shop/Modal UI, and the F1 menu (click back in to re-lock without firing).
- **On foot / aircraft**: `WASD` move/pitch, `LMB` = RT (fire), `RMB` = LT (aim), `MMB` / `H` / `Ctrl` = R3, `Shift` / `F` = L3, `Space` / `Enter` = A, `R` / `Backspace` = B, `X` / `Y`, `Q` = LB, `E` = RB, `Esc` = Menu, `Tab` = View, Arrows = D-pad (`IJKL` + `Z`/`C` also act as right stick/triggers without a controller).
- **Radial wheel (`Q`)**: Mouse selects sectors; scroll wheel cycles sub-slot items (`VICTORY_WHEEL_SCROLL_INVERT=1` inverts scroll).
- **Driving**: `W` = RT (throttle), `S` = LT (brake/reverse), `A`/`D` steer, `LShift`/`LCtrl` pitch (bikes/boats), `Space` = A, `E` = RB (handbrake), `F` = L3 (horn), `MMB` = R3 (look behind), `RMB` = LB / `LMB` = RB when the wheel is closed.
- **Tuning switches**: `VICTORY_MOUSE_SENS` (default `0.0015`), `VICTORY_MOUSE_INVERT_Y=1`, `VICTORY_WHEEL_SENS` (default `0.008`), `VICTORY_WHEEL_SCROLL_INVERT=1`, `VICTORY_VEHICLE_AUTO_CENTER=1`, `VICTORY_NATIVE_MOUSE=0`.

#### F1 Menu Controller Navigation
- Set `VICTORY_MENU_PAD=menu` (navigate F1 with slot-0 D-pad, `A`/Cross to select, `B`/Circle to go back) or `VICTORY_MENU_PAD=1` (also toggles F1 via `L3+R3` pressed within 250 ms).

#### Generic HID / PlayStation / Custom Pads
- Xbox (XInput), PS4/PS5, and generic HID DirectInput controllers work out of the box (an attached XInput pad takes priority; `VICTORY_GENERIC_PADS=0` or `VICTORY_DUALSENSE=0` disables HID/PS pads if a wheel or flight stick drifts the camera).
- Remap button indices by running `victory.exe pads` and adding `VICTORY_PAD_BUTTONS=3,2,4,1,5,6,7,8,9,10,11,12` to `victory-settings.txt`.

</details>

---

## Building From Source

Install [Rust](https://rustup.rs) (toolchain pinned in `rust-toolchain.toml`) and [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/) with **Desktop development with C++**, then run in PowerShell:

```powershell
git clone https://github.com/MahanYTT/VIctory-MA
cd VIctory-MA
copy victory.example.toml victory.toml      # set game_dir to your dump folder (outside this repo)
.\Get-NVIDIA-DLSS.cmd                       # once: NVIDIA Streamline/DLSS (~70 MB)
.\Get-D3D12.cmd                             # once, Windows 10 only: D3D12 Agility SDK (~22 MB)
powershell -ExecutionPolicy Bypass -File scripts\play-nvidia.ps1 -Exe 'D:\Games\MyDump\game_scarlett_master.exe'
```

Or build the standalone release executable directly:

```powershell
cargo build --release --locked -p victory
```

> **Smart Hardware Launcher (`Play-MyRig.cmd`):** Runs pre-flight checks (commit headroom, stray processes, P/E cores, VRAM) and picks matched settings automatically. Pass `-Summary` to turn any play log into frame-time, stall, and memory comparisons. See [docs/rig-launcher.md](docs/rig-launcher.md).

<details>
<summary><strong>Script Launcher Options (<code>scripts\play-nvidia.ps1</code> / <code>scripts\play-foxhound.ps1</code>)</strong></summary>

| Option | Effect |
| --- | --- |
| *(none)* | Series X profile, 2560x1440, DLSS Quality, uncapped FPS, frame generation off (`-FrameGen` or `-FrameGenReady` enables it) |
| `-FrameGen`, `-FrameGenX 4` | Enable frame generation at launch (`2` to `6`) |
| `-Dlss off` / `dlaa` / `balanced` / `performance` | Switch DLSS quality mode or fall back to title upscaling |
| `-Fps 60` | Frame rate cap (`30` matches stock console cadence) |
| `-SeriesS` | Series S profile (1280x720 internal, lighter GPU load) |
| `-Res 1080to1440` / `4k` | 1080p scene upscaled to 1440p, or stock 3840x2160 output |
| `-FrameGenReady` | Arm Streamline swap chain for live F1 toggling (small idle overhead) |
| `-FgType auto` / `dlss` / `fsr` / `fsr4` | Select frame-generation backend (`amd-sdk\FidelityFX\bin` or `VICTORY_FIDELITYFX_DIR` for FSR) |
| `-Preload` | Pre-translate shaders & build cached pipelines with a splash progress window (`Esc` skips) |
| `-Splash <file\|URL>` / `-NoPreloadWindow` | Custom splash background or console-only preload output |
| `-Build diag` | Build/run the diagnostics profile (captures, timelines, extra F3 metrics) |
| `-More @{VICTORY_X='1'}` / `-More VICTORY_X=1` | Add or unset (`NAME=`) any `VICTORY_*` environment switch |

</details>

---

## Starting Through Steam

<details>
<summary><strong>Steam Overlay & Steam Input Setup (Stadia / Generic Controllers)</strong></summary>

- **Using the release binary (`victory.exe`):** Add `victory.exe` (located inside your dump folder) directly via **Games → Add a Non-Steam Game → Browse** with empty Launch Options.
- **Using the repo script launcher:**
  1. Build the thin `.exe` wrapper once: `scripts\build-steam-launcher.cmd` (produces `scripts\play-foxhound.exe`).
  2. Add `scripts\play-foxhound.exe` as a Non-Steam Game in Steam.
  3. Set **Properties → Launch Options** to the path of your executable (plus any optional script flags):
     ```
     "D:\Games\MyDump\game_scarlett_master.exe" -FrameGen -Dlss quality
     ```
     (Or store one argument per line in `scripts\play-args.txt` and leave Launch Options blank.)
  4. Enable **Steam Input** (and **Generic Gamepad Configuration Support** for Stadia/HID pads) under **Steam → Settings → Controller**, and ensure **F1 → MOUSE AND KEYBOARD (`VICTORY_MNK`)** is turned off when playing with a controller.

</details>

---

## Known Limitations

- **Ray tracing**: Off by default (replaced by indirect light and reflection estimates). Enabling `VICTORY_BVH_BUILDER=1` / **F1 → RAY TRACING** is slow and has visual artifacts on this renderer base.
- **Focus requirement for Frame Generation**: Generated frames only present while the game window is focused, and take ~1 second to engage after a live toggle.
- **RTX 20/30 MFG Unlocker**: Third-party mod ([MFG-Unlocker](https://github.com/dashdogy/MFG-Unlocker)), unsupported by NVIDIA or this fork; disable via F1 or `VICTORY_MFG_UNLOCKER=` in `victory-settings.txt` if unstable. FSR 3 (2x) is the supported option on RTX 20/30.
- **Upstream base caveats**: Heat-haze and face-relocation passes are left out by default (`VICTORY_LEAVE_OUT`), and heavy cutscenes can still hitch while streaming new pipelines or assets.

---

## Reporting Issues

Check [docs/troubleshooting.md](docs/troubleshooting.md) and [docs/windows-memory.md](docs/windows-memory.md) first. When opening an issue on [VIctory-MA Issues](https://github.com/MahanYTT/VIctory-MA/issues), please state your **GPU**, **Windows version**, **release version** (`victory.exe --version`), and attach **both logs**:

1. **Play log**: `%LOCALAPPDATA%\victory\logs\` — newest `victory-ma-play-<date>-<time>-<pid>.log` (or `victory-ma-<date>-<time>.log` from the script launcher; printed on the `Log:` startup line).
2. **Crash log**: `%LOCALAPPDATA%\VIctory\data\7952987A\crashes.log` and the newest `victory-<date>-<time>-<pid>.crash.log` in `%LOCALAPPDATA%\VIctory\data\7952987A\temp\` (run `victory.exe config` if you use `VICTORY_HOME`).

---

## Documentation

| Guide | Topic |
| --- | --- |
| [docs/architecture.md](docs/architecture.md) | Loader, HLE, D3D12.X GPU layer, and GFX10→DXIL shader pipeline overview |
| [docs/dlss.md](docs/dlss.md) | NVIDIA Streamline, DLSS Super Resolution, Frame Generation, and env switches |
| [docs/troubleshooting.md](docs/troubleshooting.md) | Common startup, driver, black-screen, and runtime fixes |
| [docs/windows-memory.md](docs/windows-memory.md) | Commit budget, pagefile, and 8 GB VRAM / 32 GB RAM tuning |
| [docs/unified-memory-classes.md](docs/unified-memory-classes.md) | Copy-back by memory class (opt-in switches skipping unread write-back) |
| [docs/rig-launcher.md](docs/rig-launcher.md) | `Play-MyRig.cmd` auto-tuning wrapper and log summarizer |
| [docs/fork-ray-tracing.md](docs/fork-ray-tracing.md) | Ray tracing status and indirect light/reflection estimates |
| [docs/findings.md](docs/findings.md) | Measured frame-time and GPU/CPU optimization findings |
| [docs/crash-addresses.md](docs/crash-addresses.md) | Known title crash offsets and diagnostics |
| [docs/linux-proton.md](docs/linux-proton.md) | Experimental Linux cross-build (`cargo xwin`) and Proton guide |
| [docs/README-foxhound.md](docs/README-foxhound.md) | Upstream foxhound README and manual warm-up reference |
| [docs/asset-policy.md](docs/asset-policy.md) | Strict zero-game-asset repository policy |

---

## Credits

VIctory-MA stands on the work of the broader VIctory community and preserves full upstream git history:

- **[MahanYTT](https://github.com/MahanYTT)** — Maintainer of **VIctory-MA** (CPU submit-stall & lock-free refresh optimizations, budget-aware FG VRAM headroom, dynamic descriptor reclamation, OOM pipeline recovery, CalVer release automation, and ongoing upstream merges/audits).
- **[trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA)** — Direct upstream NVIDIA fork (DLSS Super Resolution, DLSS 2x–6x Frame Generation, AMD FSR 3 / experimental FSR 4 integration, F1 settings menu, F3 stats overlay, water-light & dark-block fixes, SDK fetchers, and 300+ measured RTX runs).
- **[readmet3xt-lab/foxhound](https://github.com/readmet3xt-lab/foxhound)** — High-performance renderer base (native Series X 1440p, GPU-side memory compares, card steps, descriptor/write-watch architecture, and light estimates).
- **[Marvisak/VIctory](https://github.com/Marvisak/VIctory)** and contributors — Original VIctory compatibility layer (native x86-64 loader, console HLE, D3D12.X backend, and RDNA2→DXIL shader translator).
- **Community forks & contributors** whose research and PRs shaped the codebase:
  - [fxceless/victory-fork](https://github.com/fxceless/victory-fork) (two-plane Series S UI composition, face network fixes)
  - [codec-d/cool_fox](https://github.com/codec-d/cool_fox) & [DoubleGhosty/cool_fox](https://github.com/DoubleGhosty/cool_fox) (renderer & AMD DXIL shader fixes)
  - [DexNom/VIctory](https://github.com/DexNom/VIctory) (upscaler/FidelityFX path research & shader size queries)
  - [avatarmanz/VIctory-7900XTX](https://github.com/avatarmanz/VIctory-7900XTX), [Belobug/VIctory-Belobug-AMD](https://github.com/Belobug/VIctory-Belobug-AMD), and [skornuta/victory-memory-stack](https://github.com/skornuta/victory-memory-stack) (packed indirect budgets & memory research)
  - [saifzetoney-ui](https://github.com/saifzetoney-ui) — AMD RDNA4 DXIL raw-buffer crash fix ([MahanYTT/VIctory-MA#3](https://github.com/MahanYTT/VIctory-MA/pull/3))
  - [DueTonight](https://github.com/DueTonight) and [mikan123pro](https://github.com/mikan123pro) — Save sharing (F1 export/import) testing ([discussion #520](https://github.com/trustno1-coder/VIctory-NVIDIA/discussions/520))
- **Third-party runtimes (loaded dynamically at runtime, never bundled)**: NVIDIA Streamline, DLSS, and Reflex (NVIDIA); AMD FidelityFX SDK (AMD); DirectX 12 Agility SDK (Microsoft).
- Significant portions of both upstream VIctory-NVIDIA and VIctory-MA were developed with [Claude Code](https://claude.com/claude-code).

---

## Star History

<a href="https://www.star-history.com/?repos=mahanytt%2Fvictory-ma&type=date&legend=bottom-right">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=mahanytt/victory-ma&type=date&theme=dark&legend=bottom-right" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=mahanytt/victory-ma&type=date&legend=bottom-right" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=mahanytt/victory-ma&type=date&legend=bottom-right" />
 </picture>
</a>

---

## License

Licensed under **GPL-3.0-or-later**, matching VIctory, foxhound, and VIctory-NVIDIA. See [LICENSE](LICENSE). The single non-covered binary table file (`crates/victory-formats/src/bcpack-tables.bin`) is documented in [docs/asset-policy.md](docs/asset-policy.md).
