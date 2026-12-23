# VIctory-MA v2026.12.23-ma.1 — Integrated Deck Launcher, Save Backups & Blackwell RT / Reflex v2

## What Changed

### Integrated VIctory-MA Deck Launcher
- **Single-exe launcher + runtime:** Running `victory.exe` with no arguments opens the native Rust `VIctory-MA` Deck GUI; passing CLI flags or launching via scripts continues to run the runtime/CLI directly. Includes embedded icon/version resources and self-update with SHA-256 verification and automatic backup/cleanup.
- **GPU-accelerated UI (`wgpu` DX12):** VSync-paced animations on `PLAY` and during active transitions/downloads, dropping to **0% idle CPU** when unfocused, on `SAVES`/`UPDATES`/`SETTINGS`, or while the game is running.
- **Honest status & hardware panels:** Removed fake FPS/VRAM estimates and the `FPS Lab` tab. `PLAY` now displays real hardware specs, the active setup summary, live runtime checks (game exe, Agility SDK, active upscaler SDK, NVIDIA shader heap with one-click 2 GB fix), centered preset buttons, and colour-coded status toasts.
- **Save management:** Added the `SAVES` tab with backup creation, restore, deletion, retention pruning, and zip import with zip-slip protection.
- **Settings overhaul:** Exact-width tab underlines, live search, segmented pill controls for short options, themed dropdowns for long lists and engine overrides, distinct `Dark` / `Light` / `Amber` swatches, smooth scrolling, and a sticky inspector showing each setting's exact config target (`settings.ini`, `menu_style.ini`, `bindings.ini`, `deck.json`, or `launch env`).
- **Config & SDK discovery:** Wired `VICTORY_HOME` discovery for `victory.toml`, `bindings.ini`, Agility SDK, Intel XeSS, and MFG Unlocker; fixed `rain_fix` INI hydration; and added basename fallback for `nv-profile`.
- **Release workflow:** Now tracks `launcher/` changes and attaches `SHA256SUMS.txt` alongside `victory.exe`.

### GPU, Shader, Overlay & Input Updates
- **Blackwell RT, pacing & image quality:** Blackwell RT containment, Reflex v2 pacing, Ray Reconstruction water improvements, 16× anisotropic filtering, and wide-tile shader handling.
- **In-game overlay:** Refreshed green/coral pixel telemetry card with Frame Generation hero readout, smooth FPS easing, and notched pixel border.
