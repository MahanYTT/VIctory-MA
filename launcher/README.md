# VIctory-MA Deck

Pure-Rust desktop launcher (`iced` + `wgpu`) for [MahanYTT/VIctory-MA](https://github.com/MahanYTT/VIctory-MA).

- **Simple, zero-clutter UI:** 4 tabs (`PLAY`, `FPS LAB`, `DOWNLOADS`, `SETTINGS`), zero AI features, zero decorative status dots.
- **Dot-matrix halftone identity:** Victory Green (`#9BF06A`) + Vice Coral (`#FF5D4D`) on obsidian, with `MA Light Mist` and `Green + Amber` theme switches.
- **100% custom frameless window:** MA Music-inspired hanging top-right notch (`— □ ×`), drag band, double-click maximize, edge/corner resize, Windows 11 DWM rounding, Linux Wayland/X11 & Hyprland guard.
- **100% Vodka settings parity:** 6-card picture-tile `SIMPLE` view + searchable `PRO` view covering every key from `skuza-oss/vodka` written losslessly to `settings.ini` and `bindings.ini`.
- **Calibrated FPS & VRAM estimator:** CPU-bound baseline grounded in `VIctory-MA/docs/recommended-settings.md` and Vodka's `vram-model.json`.
- **GitHub auto-updater (no game files):** Downloads and atomically swaps only open-source `victory.exe` releases from `MahanYTT/VIctory-MA`, with SHA-256 verification and 1-click rollback.

## Build & Run

```powershell
cargo test --workspace
cargo run --release -p victory-deck
```

On Linux, install `libxkbcommon-dev libwayland-dev libgtk-3-dev libfontconfig1-dev`, then run `cargo build --release -p victory-deck` (launches `victory.exe` via `umu-run`, Proton, or Wine).
