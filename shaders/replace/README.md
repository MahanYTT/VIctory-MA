# Replacement Shaders (`shader-replace`)

Optional hand-authored SM 6.6 HLSL replacements for individual title programs,
chosen by each program's 16-hex BLAKE3 hash (`hash=` in `shader translated` /
`shader does not translate` logs).

> **Asset Policy (Rule #1)**: Never commit game-derived files, shader dumps,
> disassembly, or decompiled title shaders to this repository (`docs/asset-policy.md`).
> Keep any private/local replacements outside the repo via `VICTORY_SHADER_REPLACE=<dir>`
> or place compiled `.dxil` / `.views` / `.interface` files beside `victory.exe`
> in `<exe_dir>\shader-replace\`.

## Folder Resolution & Environment Switches

1. `VICTORY_SHADER_REPLACE=0` (or `off` / `none`): disables all replacements cleanly.
2. `VICTORY_SHADER_REPLACE=<dir>`: loads replacements from `<dir>` (startup fails with
   an error if `<dir>` does not exist or cannot be read).
3. Default (unset): checks `<exe_dir>\shader-replace`, `<exe_dir>\..\shader-replace`,
   and `<exe_dir>\..\..\shader-replace` (`target\shader-replace` in a Cargo build tree).
   Missing default folders are a silent no-op.
4. `VICTORY_NATIVE_SHADERS=<hash1,hash2,...>`: keeps the listed 16-hex hashes on the
   translator even when replacement files exist in the folder (whitespace, `,`, or `;`
   separated).
5. `VICTORY_SHADER_SAVE=<dir>`: dumps each encountered container (`<hash>.<stage>.cdxil`)
   and its unmodified translator output (`<hash>.<stage>.dxil`) before replacement is
   applied.

## File Naming & Compilation

- `<16-lowercase-hex>.<compute|pixel|vertex|mesh>.dxil` — compiled SM 6.6 DXIL container
  with **no** embedded `RTS0` root signature (`[RootSignature(...)]` is refused).
- `heap-2097152/<hash>.<stage>.dxil` — optional wide-heap variant selected automatically
  when the host descriptor heap runs at 2M slots (`view_heap_limit() >= 2097151`).
- `<hash>.<stage>.views` — optional DXR 1.1 ray-tracing acceleration-structure
  declarations (see below).
- `<hash>.<stage>.interface` — optional host binding interface for a program that does
  not translate (see below).

If `.hlsl` files are placed in `shaders/replace/`, `apps/victory/build.rs` compiles them
automatically during `cargo build` using `dxc.exe` (`DXC` env var, else newest Windows
Kits `x64\dxc.exe`, else `dxc` on `PATH`) with:

```text
dxc -nologo -T <cs|ps|vs|ms>_6_6 -E main -HV 2021 -O3 -Qstrip_reflect <in.hlsl> -Fo <out.dxil>
```

Files containing `#include "view_heap_layout.hlsli"` are compiled twice: once for the
1M portable heap (`-DVICTORY_VIEW_HEAP_SIZE=1000000u` -> `target/shader-replace/`) and
once for the 2M wide heap (`-DVICTORY_VIEW_HEAP_SIZE=2097152u` ->
`target/shader-replace/heap-2097152/`). Containers compiled with `-Vd` (zero digest) are
accepted: `shader_replace` computes and stamps the DXBC container digest automatically.

## Binding Contract (VIctory-MA Host Root Signature)

Only the DXIL bytes are replaced (after `shader_cache` returns, so the disk cache never
stores replacement bytes). Every resource binding in the container's `PSV0` part is
verified against the program's host root signature at first use:

- **User data (`b0, space0`)**: `cbuffer UserData : register(b0, space0) { uint4 ud[N / 4]; }`
  where `N` is a multiple of 4 covering the program's user-data dwords (`Constants`,
  `Table` descriptor-heap base indices, and host-computed `Other(...)` dwords).
- **Direct heap indexing (SM 6.6)**: `ResourceDescriptorHeap[i]` and
  `SamplerDescriptorHeap[i]` (both `*_HEAP_DIRECTLY_INDEXED` flags are enabled).
- **Root views (`space1`, register = title root parameter index)**:
  - `b<slot>, space1`: root CBV
  - `t<slot>, space1`: raw SRV (`ByteAddressBuffer`)
  - `u<slot>, space1`: raw UAV (`RWByteAddressBuffer`)
- **Layer-owned slots (`space1`)** (only bound when declared by the translation or `.interface`):
  - `t255`: `SLOT_STRIDES` (buffer stride / format-kind table; triggers bindless heap buffer prep)
  - `t252`: `SLOT_TABLE_STRIDES` (same table for table-only shaders without full bindless sweep)
  - `t250`: `SLOT_VIEW_ADDRESSES` (guest buffer addresses by resource-heap slot)
  - `t254`, `u253`: `SLOT_MEMORY` / `SLOT_FAULTS` (title memory directory & page-fault sink)
  - `t230..t241`: `SLOT_TLAS_BASE..=SLOT_TLAS_MAX` (`RaytracingAccelerationStructure`)
  - `t242`: `SLOT_EMPTY_TLAS` (empty fallback `RaytracingAccelerationStructure`)
- **Immediate static samplers (`s<n>, space0`)**: `SamplerState` / `SamplerComparisonState`
  up to the program's declared static sampler count.

The exact host interface for any program is printed in `shader replaced` and
`shader replacement refused` log lines, and offline validation works via:

```powershell
$env:VICTORY_SHADER_REPLACE = "C:\path\to\shader-replace"
.\target\release\victory.exe translate <path-to-cdxil> --validate --pipelines --list
```

## Structure Views (`.views`)

To declare host DXR 1.1 top-level acceleration structures for a replacement, place
`<hash>.<stage>.views` beside `<hash>.<stage>.dxil`:

```text
# k (0..11 -> t230..t241 space1)   root_parameter   dword (multiple of 8)
0 1 24
# Optional: also bind t242 (empty TLAS) for heap-indexed RaytracingAccelerationStructure queries
heap
```

## Untranslated Programs (`.interface`)

If a title program fails to translate, place `<hash>.<stage>.interface` beside its `.dxil`
to synthesize `HostShader`'s root signature from the console layout (`Constants`, `Table`,
and `Descriptor` parameters) plus any host-computed entries:

```text
strides                                         # t255 space1 (SLOT_STRIDES)
table-strides                                   # t252 space1 (SLOT_TABLE_STRIDES)
view-addresses                                  # t250 space1 (SLOT_VIEW_ADDRESSES)
memory                                          # t254 + u253 space1 (SLOT_MEMORY / SLOT_FAULTS)
user 8 memory-base                              # USER_MEMORY_BASE at user-data dword 8
user 9 pixel-mask                               # USER_PIXEL_MASK at user-data dword 9
user 10 dispatch-threads-x 64                   # USER_DISPATCH_THREADS_X (group width 64)
user 11 view-bias 2                             # USER_VIEW_BIAS for root parameter 2
user 12 view-address 1 16                       # USER_VIEW_ADDRESS lo/hi at dwords 12..13
user 14 root-address 3                          # USER_ROOT_ADDRESS lo/hi at dwords 14..15
sampler 0 00000000 00c00000 18500000 00000000   # s0 space0
sampler 1 00003092 00c00000 18500000 00000000 compare
```
