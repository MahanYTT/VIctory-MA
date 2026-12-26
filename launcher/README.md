# VIctory-MA Launcher

Built-in pure-Rust launcher (`iced` + `wgpu`) embedded directly into `victory.exe` for [MahanYTT/VIctory-MA](https://github.com/MahanYTT/VIctory-MA).

Drop the single `victory.exe` beside `game_scarlett_master.exe` and launch it. There is no separate launcher install and no game-folder picker.

- **Four screens:** `PLAY`, `SAVES`, `UPDATES`, `SETTINGS`, in a frameless window with a hanging top-right notch. Dark, light and amber palettes; every text colour is tested to WCAG AA contrast in all three.
- **Only real numbers:** detected GPU, CPU and RAM, files found on disk, save slots, the build tag, the active configuration. There are no FPS or VRAM estimates, and what cannot be detected is shown as unknown.
- **Settings parity:** all 132 engine keys of `victory-game::settings::SETTINGS` (the Picture options plus the 51-key Engine overrides page), all 39 `bindings.ini` actions and all 12 binding preferences. The inspector names the file, entry and `VICTORY_*` variable behind each setting and when it takes effect. Every change can be undone (`Ctrl+Z`).
- **Saves:** one-click backup, folder or `.zip` import with a preview, restore with undo.
- **Self-update:** downloads only `victory.exe` from GitHub Releases, checks size, SHA-256 and PE header, backs up saves, swaps the file and puts it back if that fails. Any listed release can be installed, so rolling back is the same step.

## Motion and idle cost

Widgets animate themselves and ask for the next frame only while something moves (`controls.rs`, `halftone.rs`, `smooth_scroll.rs`). At rest, in the background and while the game runs, the launcher draws nothing. `harness.rs` lays out and drives every screen offscreen and fails if one keeps asking for frames, or if any text is cut off between 860x580 and 4K.

## Keyboard

`Tab` / `Shift+Tab` move, `Enter` or `Space` press, arrow keys change a rail, `Esc` steps back, `Ctrl+1` to `Ctrl+4` switch screens, `Ctrl+F` finds a setting.

## Build and test

Run from `launcher/`:

```powershell
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run --release -p victory-deck
```

To try a build without touching your own profile, point `VICTORY_HOME` at an empty folder and `VICTORY_DECK_CONFIG` at a `deck.json` of its own. Screenshots of every screen at every tested size:

```powershell
$env:VICTORY_DECK_SHOTS = "shots"; cargo test -p victory-deck screenshots -- --ignored
```

On Linux, install `libxkbcommon-dev libwayland-dev libgtk-3-dev libfontconfig1-dev`, then build with `cargo build --release -p victory-deck` (launches `victory.exe` via `umu-run`, Proton, or Wine).
