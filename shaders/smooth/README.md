# Smooth lamp shadows

`b1eb5db361c10621.compute.hlsl` is the softer spatial filter that **Smooth lamp shadows** (`VICTORY_SHADOW_SMOOTHING`, on by default) uses for ray-traced local lamp shadows above Low. With the setting off, `shaders/replace/b1eb5db361c10621.compute.hlsl` runs instead.

`crates/victory-gpu/build.rs` compiles this HLSL file at build time via `dxc.exe` into `target/shader-replace/smooth/b1eb5db361c10621.compute.dxil` and embeds the compiled container into `victory-gpu` (no `.dxil` binary is committed to the repository).
