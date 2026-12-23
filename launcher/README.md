# VIctory-MA Launcher

Built-in pure-Rust launcher (`iced` + `wgpu`) embedded directly into `victory.exe` for [MahanYTT/VIctory-MA](https://github.com/MahanYTT/VIctory-MA).

Drop the single `victory.exe` beside `game_scarlett_master.exe` and launch it — no separate launcher install and no game-folder picker needed.

- **Simple, zero-clutter UI:** 4 tabs (`PLAY`, `FPS LAB`, `DOWNLOADS`, `SETTINGS`), dot-matrix halftone identity (`Victory Green` + `Vice Coral` with `MA Light Mist` and `Green + Amber` themes), and a custom frameless window with a hanging top-right notch.
- **Exact VIctory-MA settings parity:** Covers all 128 engine keys from `victory-game::settings::SETTINGS` (Picture options plus the 51-key Engine Overrides subview), all 39 `bindings.ini` actions, and all 12 binding preference keys, persisted losslessly to `settings.ini` and `bindings.ini`.
- **Calibrated FPS & VRAM estimator:** Dual-bottleneck CPU/GPU roofline and memory model anchored to `VIctory-MA/docs/recommended-settings.md`, respecting the active `frame_rate` cap and Series X / PS5 Pro shared memory budgets.
- **Self-replacing auto-updater (no game files):** Downloads and atomically swaps only open-source `victory.exe` releases from `MahanYTT/VIctory-MA` with SHA-256 verification and rollback.

## Build & Test

Run from `launcher/`:

```powershell
cargo test --workspace
cargo run --release -p victory-deck
```

On Linux, install `libxkbcommon-dev libwayland-dev libgtk-3-dev libfontconfig1-dev`, then build with `cargo build --release -p victory-deck` (launches `victory.exe` via `umu-run`, Proton, or Wine).
