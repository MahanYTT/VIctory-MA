//! GPU compute detiling of 2D GFX10 tiled textures (non-XOR modes, full
//! GFX10.3 RB+ pipe/bank XOR modes for Series X and Series S with
//! `pipe_bank_xor`, and packed 4 KiB / 64 KiB mip-tails).
//!
//! Each thread processes a 4-element horizontal strip inside an `[8, 8, 1]`
//! workgroup (`32 x 8` elements per workgroup) so neighbouring rows within a
//! 256-byte micro-tile hit the same L1 cache line while issuing coalesced
//! `Load4` / `Store4` transfers (16 B, 32 B, or 64 B per thread). Within a
//! batched upload wave (`record_wave`), up to six compatible mips sharing an
//! upload arena, scratch arena, and swizzle signature are coalesced into a
//! single multi-mip compute dispatch.
//!
//! Environment switches:
//! - `VICTORY_GPU_DETILE` (default on): global kill-switch; `0`/`off` keeps
//!   every mip on the CPU detile path.
//! - `VICTORY_DETILE_GPU_XOR` (default on): enables GFX10 pipe/bank XOR
//!   swizzle modes (`_X`, `_T`) and packed mip-tail GPU detiling.
//! - `VICTORY_BATCH_DETILE` (default on): batches scratch barriers and
//!   multi-mip compute dispatches across each wave.
//!
//! The GFX10.3 RB+ swizzle bit equations follow AMD's address library
//! (addrlib, `gfx10SwizzlePattern.h`), carrying this notice:
//!
//! Copyright (C) 2007-2026 Advanced Micro Devices, Inc. All rights reserved.
//! SPDX-License-Identifier: MIT
//!
//! Permission is hereby granted, free of charge, to any person obtaining a
//! copy of this software and associated documentation files (the
//! "Software"), to deal in the Software without restriction, including
//! without limitation the rights to use, copy, modify, merge, publish,
//! distribute, sublicense, and/or sell copies of the Software, and to permit
//! persons to whom the Software is furnished to do so, subject to the
//! following conditions: the above copyright notice and this permission
//! notice shall be included in all copies or substantial portions of the
//! Software. THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
//! EXPRESS OR IMPLIED.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use victory_formats::texture::{Dimension, Layout, Swizzle};
use windows::core::{Interface, s};
use windows::Win32::Graphics::Direct3D12::*;

use crate::console::Console;
use crate::hostmem::Pool;

const SINGLE_CONSTANTS: u32 = 16;
const MULTI_CONSTANTS: u32 = 48;
const MULTI_MAX_MIPS: usize = 6;
const MULTI_MAX_WGS: u32 = 65_535;

/// Tight 16-DWORD root constant block for a single-mip compute dispatch.
/// Every field is a plain scalar matching `cbuffer Params : register(b0)`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SingleParams {
    // cbuffer slot 0 (16 bytes)
    width_height: u32, // width (low 16) | (height << 16)
    row_pitch: u32,    // linear output row pitch in bytes
    packed_meta: u32,  // bpe | (bw_log2 << 8) | (bh_log2 << 16) | (block_log2 << 24)
    blocks_xor: u32,   // blocks_per_row (low 16) | (xor_base << 16)
    // cbuffer slot 1 (16 bytes)
    tail_xy: u32,      // tail_x (low 16) | (tail_y << 16)
    xf89: u32,         // x8 | (x9 << 16)
    yf89: u32,         // y8 | (y9 << 16)
    _reserved: u32,    // 0
    // cbuffer slot 2 (16 bytes)
    xf01: u32,         // x0 | (x1 << 16)
    xf23: u32,         // x2 | (x3 << 16)
    xf45: u32,         // x4 | (x5 << 16)
    xf67: u32,         // x6 | (x7 << 16)
    // cbuffer slot 3 (16 bytes)
    yf01: u32,         // y0 | (y1 << 16)
    yf23: u32,         // y2 | (y3 << 16)
    yf45: u32,         // y4 | (y5 << 16)
    yf67: u32,         // y6 | (y7 << 16)
}

const _: () = assert!(size_of::<SingleParams>() == 64);
const _: () = assert!(size_of::<SingleParams>() == SINGLE_CONSTANTS as usize * 4);

impl SingleParams {
    fn width(self) -> u32 {
        self.width_height & 0xFFFF
    }

    fn height(self) -> u32 {
        self.width_height >> 16
    }

    fn bpe(self) -> u32 {
        self.packed_meta & 0xFF
    }

    fn blocks_per_row(self) -> u16 {
        (self.blocks_xor & 0xFFFF) as u16
    }

    fn xor_base(self) -> u16 {
        (self.blocks_xor >> 16) as u16
    }

    fn tail_x(self) -> u16 {
        (self.tail_xy & 0xFFFF) as u16
    }

    fn tail_y(self) -> u16 {
        (self.tail_xy >> 16) as u16
    }

    fn workgroups_2d(self) -> (u32, u32) {
        (self.width().div_ceil(32), self.height().div_ceil(8))
    }

    fn swizzle_key(self) -> SwizzleKey {
        SwizzleKey {
            packed_meta: self.packed_meta,
            xor_base: self.xor_base(),
            xf01: self.xf01,
            xf23: self.xf23,
            xf45: self.xf45,
            xf67: self.xf67,
            xf89: self.xf89,
            yf01: self.yf01,
            yf23: self.yf23,
            yf45: self.yf45,
            yf67: self.yf67,
            yf89: self.yf89,
        }
    }

    fn as_words(&self) -> [u32; SINGLE_CONSTANTS as usize] {
        [
            self.width_height,
            self.row_pitch,
            self.packed_meta,
            self.blocks_xor,
            self.tail_xy,
            self.xf89,
            self.yf89,
            self._reserved,
            self.xf01,
            self.xf23,
            self.xf45,
            self.xf67,
            self.yf01,
            self.yf23,
            self.yf45,
            self.yf67,
        ]
    }
}

/// Tight 48-DWORD root constant block for up to 6 mips in one compute dispatch.
/// Every array element is a 16-byte `uint4` matching `cbuffer MultiParams : register(b0)`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MultiParams {
    // cbuffer slot 0 (16 bytes)
    packed_meta: u32,
    xor_count: u32, // xor_base (low 16) | (mip_count << 16)
    xf89: u32,
    yf89: u32,
    // cbuffer slot 1 (16 bytes)
    xf01: u32,
    xf23: u32,
    xf45: u32,
    xf67: u32,
    // cbuffer slot 2 (16 bytes)
    yf01: u32,
    yf23: u32,
    yf45: u32,
    yf67: u32,
    // cbuffer slots 3..8 (96 bytes): [src_offset, dst_offset, width | (height << 16), row_pitch]
    mip_a: [[u32; 4]; MULTI_MAX_MIPS],
    // cbuffer slots 9..11 (48 bytes): [tb_even, wg_end_even, tb_odd, wg_end_odd]
    // where tb = tail_x (0..7) | (tail_y << 8) (8..15) | (blocks_per_row << 16) (16..31).
    mip_b: [[u32; 4]; MULTI_MAX_MIPS / 2],
}

const _: () = assert!(size_of::<MultiParams>() == 192);
const _: () = assert!(size_of::<MultiParams>() == MULTI_CONSTANTS as usize * 4);

impl MultiParams {
    fn as_words(&self) -> [u32; MULTI_CONSTANTS as usize] {
        let mut out = [0u32; MULTI_CONSTANTS as usize];
        out[..12].copy_from_slice(&[
            self.packed_meta,
            self.xor_count,
            self.xf89,
            self.yf89,
            self.xf01,
            self.xf23,
            self.xf45,
            self.xf67,
            self.yf01,
            self.yf23,
            self.yf45,
            self.yf67,
        ]);
        for (i, a) in self.mip_a.iter().enumerate() {
            out[12 + i * 4..12 + (i + 1) * 4].copy_from_slice(a);
        }
        for (i, b) in self.mip_b.iter().enumerate() {
            out[36 + i * 4..36 + (i + 1) * 4].copy_from_slice(b);
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SwizzleKey {
    packed_meta: u32,
    xor_base: u16,
    xf01: u32,
    xf23: u32,
    xf45: u32,
    xf67: u32,
    xf89: u32,
    yf01: u32,
    yf23: u32,
    yf45: u32,
    yf67: u32,
    yf89: u32,
}

const SHADER: &str = r#"
cbuffer Params : register(b0) {
    uint width_height;
    uint row_pitch;
    uint packed_meta;
    uint blocks_xor;
    uint tail_xy;
    uint xf89;
    uint yf89;
    uint _reserved;
    uint xf01;
    uint xf23;
    uint xf45;
    uint xf67;
    uint yf01;
    uint yf23;
    uint yf45;
    uint yf67;
};
ByteAddressBuffer tiled : register(t0);
RWByteAddressBuffer out_bytes : register(u0);

uint fold_axis_hi(uint c, uint f23, uint f45, uint f67, uint f89) {
    uint acc = 0u;
    acc ^= ((c & 4u)   != 0u) ? (f23 & 0xFFFFu) : 0u;
    acc ^= ((c & 8u)   != 0u) ? (f23 >> 16)     : 0u;
    acc ^= ((c & 16u)  != 0u) ? (f45 & 0xFFFFu) : 0u;
    acc ^= ((c & 32u)  != 0u) ? (f45 >> 16)     : 0u;
    acc ^= ((c & 64u)  != 0u) ? (f67 & 0xFFFFu) : 0u;
    acc ^= ((c & 128u) != 0u) ? (f67 >> 16)     : 0u;
    acc ^= ((c & 256u) != 0u) ? (f89 & 0xFFFFu) : 0u;
    acc ^= ((c & 512u) != 0u) ? (f89 >> 16)     : 0u;
    return acc;
}

uint fold_axis_full(uint c, uint f01, uint f23, uint f45, uint f67, uint f89) {
    uint acc = fold_axis_hi(c, f23, f45, f67, f89);
    acc ^= ((c & 1u) != 0u) ? (f01 & 0xFFFFu) : 0u;
    acc ^= ((c & 2u) != 0u) ? (f01 >> 16)     : 0u;
    return acc;
}

void detile_strip_bpe4(
    uint x, uint y, uint width, uint row_pitch_b,
    uint src_base, uint dst_base,
    uint bw_log2, uint bh_log2, uint block_log2,
    uint blocks_per_row, uint xor_base, uint tail_x, uint tail_y
) {
    uint tx = x + tail_x;
    uint ty = y + tail_y;
    uint y_xor = xor_base ^ fold_axis_full(ty, yf01, yf23, yf45, yf67, yf89);
    uint row_blocks = (ty >> bh_log2) * blocks_per_row;
    uint x0 = xf01 & 0xFFFFu;
    uint x1 = xf01 >> 16;
    uint dst = dst_base + y * row_pitch_b + x * 4u;

    uint s0 = 0u, s1 = 0u, s2 = 0u, s3 = 0u;
    [branch] if ((tail_x & 3u) == 0u && bw_log2 >= 2u) {
        uint block_base = src_base + ((row_blocks + (tx >> bw_log2)) << block_log2);
        uint off0 = y_xor ^ fold_axis_hi(tx, xf23, xf45, xf67, xf89);
        s0 = block_base + off0;
        [branch] if (x + 3u < width && (off0 & (x0 | x1)) == 0u) {
            [branch] if (x0 == 4u && x1 == 8u) {
                out_bytes.Store4(dst, tiled.Load4(s0));
                return;
            } else [branch] if (x0 == 4u && x1 == 16u) {
                out_bytes.Store4(dst, uint4(tiled.Load2(s0), tiled.Load2(s0 + 16u)));
                return;
            }
        }
        s1 = block_base + (off0 ^ x0);
        s2 = block_base + (off0 ^ x1);
        s3 = block_base + (off0 ^ x0 ^ x1);
    } else {
        uint tx1 = tx + 1u;
        uint tx2 = tx + 2u;
        uint tx3 = tx + 3u;
        s0 = src_base + ((row_blocks + (tx  >> bw_log2)) << block_log2)
           + (y_xor ^ fold_axis_full(tx,  xf01, xf23, xf45, xf67, xf89));
        s1 = src_base + ((row_blocks + (tx1 >> bw_log2)) << block_log2)
           + (y_xor ^ fold_axis_full(tx1, xf01, xf23, xf45, xf67, xf89));
        s2 = src_base + ((row_blocks + (tx2 >> bw_log2)) << block_log2)
           + (y_xor ^ fold_axis_full(tx2, xf01, xf23, xf45, xf67, xf89));
        s3 = src_base + ((row_blocks + (tx3 >> bw_log2)) << block_log2)
           + (y_xor ^ fold_axis_full(tx3, xf01, xf23, xf45, xf67, xf89));
    }

    [branch] if (x + 3u < width) {
        uint4 v;
        [branch] if (s1 == s0 + 4u && s2 == s0 + 8u && s3 == s0 + 12u) {
            v = tiled.Load4(s0);
        } else [branch] if (s1 == s0 + 4u && s3 == s2 + 4u) {
            v = uint4(tiled.Load2(s0), tiled.Load2(s2));
        } else {
            v = uint4(tiled.Load(s0), tiled.Load(s1), tiled.Load(s2), tiled.Load(s3));
        }
        out_bytes.Store4(dst, v);
    } else {
        out_bytes.Store(dst, tiled.Load(s0));
        [branch] if (x + 1u < width) { out_bytes.Store(dst + 4u, tiled.Load(s1)); }
        [branch] if (x + 2u < width) { out_bytes.Store(dst + 8u, tiled.Load(s2)); }
    }
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint width = width_height & 0xFFFFu;
    uint height = width_height >> 16;
    uint x = id.x * 4u;
    uint y = id.y;
    [branch] if (x >= width || y >= height) {
        return;
    }
    uint bw_log2 = (packed_meta >> 8) & 0xFFu;
    uint bh_log2 = (packed_meta >> 16) & 0xFFu;
    uint block_log2 = packed_meta >> 24;
    uint blocks_per_row = blocks_xor & 0xFFFFu;
    uint xor_base = blocks_xor >> 16;
    uint tail_x = tail_xy & 0xFFFFu;
    uint tail_y = tail_xy >> 16;
    detile_strip_bpe4(
        x, y, width, row_pitch,
        0u, 0u,
        bw_log2, bh_log2, block_log2,
        blocks_per_row, xor_base, tail_x, tail_y
    );
}
groupshared uint4 g_tile8[8][17];

[numthreads(16, 8, 1)]
void main_bpe8(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID, uint3 id : SV_DispatchThreadID) {
    uint width = width_height & 0xFFFFu;
    uint height = width_height >> 16;
    uint bw_log2 = (packed_meta >> 8) & 0xFFu;
    uint bh_log2 = (packed_meta >> 16) & 0xFFu;
    uint block_log2 = packed_meta >> 24;
    uint blocks_per_row = blocks_xor & 0xFFFFu;
    uint xor_base = blocks_xor >> 16;
    uint tail_x = tail_xy & 0xFFFFu;
    uint tail_y = tail_xy >> 16;

    uint x0 = xf01 & 0xFFFFu;
    uint x1 = xf01 >> 16;
    uint x2 = xf23 & 0xFFFFu;
    uint y0 = yf01 & 0xFFFFu;
    uint y1 = yf01 >> 16;
    bool is_s = (x0 == 8u && x1 == 64u && x2 == 128u && y0 == 16u && y1 == 32u);
    bool is_d = (x0 == 8u && x1 == 32u && x2 == 64u  && y0 == 16u && y1 == 128u);
    bool is_z = (x0 == 8u && x1 == 32u && x2 == 128u && y0 == 16u && y1 == 64u);

    // Uniform fast path: 128 threads read 8 contiguous 256 B (8x4) micro-tiles
    // from PCIe/sysmem upload memory into LDS, then write coalesced linear rows.
    [branch] if ((tail_x & 7u) == 0u && (tail_y & 3u) == 0u
                 && bw_log2 >= 3u && bh_log2 >= 2u && (is_s || is_d || is_z)) {
        uint tid = gtid.y * 16u + gtid.x;
        uint tile = tid >> 4;
        uint lane = tid & 15u;
        uint tx_tile = tile & 3u;
        uint ty_tile = tile >> 2;
        uint ly = is_s ? (lane & 3u)
                : is_d ? ((lane & 1u) | ((lane >> 2) & 2u))
                       : ((lane & 1u) | ((lane >> 1) & 2u));
        uint lx_pair = is_s ? (lane >> 2)
                     : is_d ? ((lane >> 1) & 3u)
                            : (((lane >> 1) & 1u) | ((lane >> 2) & 2u));
        uint rx = gid.x * 32u + tx_tile * 8u + lx_pair * 2u;
        uint ry = gid.y * 8u  + ty_tile * 4u + ly;

        uint bx_t = gid.x * 32u + tx_tile * 8u + tail_x;
        uint by_t = gid.y * 8u  + ty_tile * 4u + tail_y;
        uint tile_base = (((by_t >> bh_log2) * blocks_per_row + (bx_t >> bw_log2)) << block_log2)
                       + (xor_base ^ fold_axis_hi(by_t, yf23, yf45, yf67, yf89)
                                   ^ fold_axis_hi(bx_t, xf23, xf45, xf67, xf89));
        uint4 v = uint4(0u, 0u, 0u, 0u);
        if (rx < width && ry < height) {
            uint src = tile_base + lane * 16u;
            v = (rx + 1u < width) ? tiled.Load4(src) : uint4(tiled.Load2(src), 0u, 0u);
        }
        g_tile8[ty_tile * 4u + ly][tx_tile * 4u + lx_pair] = v;
        GroupMemoryBarrierWithGroupSync();

        uint wx = id.x * 2u;
        uint wy = id.y;
        if (wx < width && wy < height) {
            uint dst = wy * row_pitch + wx * 8u;
            uint4 q = g_tile8[gtid.y][gtid.x];
            if (wx + 1u < width) {
                out_bytes.Store4(dst, q);
            } else {
                out_bytes.Store2(dst, q.xy);
            }
        }
        return;
    }

    uint x = id.x * 2u;
    uint y = id.y;
    [branch] if (x >= width || y >= height) {
        return;
    }

    uint tx = x + tail_x;
    uint ty = y + tail_y;
    uint y_xor = xor_base ^ fold_axis_full(ty, yf01, yf23, yf45, yf67, yf89);
    uint row_blocks = (ty >> bh_log2) * blocks_per_row;
    uint dst = y * row_pitch + x * 8u;

    // For bpe == 8, MICRO_S/D/Z all place bx(0) at address bit 3 (+8 B), so any
    // even aligned pair inside a block is a single contiguous 16 B Load4.
    [branch] if ((tail_x & 1u) == 0u && bw_log2 >= 1u && x + 1u < width) {
        uint block_base = (row_blocks + (tx >> bw_log2)) << block_log2;
        uint off0 = y_xor ^ fold_axis_hi(tx, xf23, xf45, xf67, xf89)
                          ^ (((tx & 2u) != 0u) ? (xf01 >> 16) : 0u);
        out_bytes.Store4(dst, tiled.Load4(block_base + off0));
        return;
    }

    uint s0 = ((row_blocks + (tx >> bw_log2)) << block_log2)
            + (y_xor ^ fold_axis_full(tx, xf01, xf23, xf45, xf67, xf89));
    [branch] if (x + 1u < width) {
        uint tx1 = tx + 1u;
        uint s1 = ((row_blocks + (tx1 >> bw_log2)) << block_log2)
                + (y_xor ^ fold_axis_full(tx1, xf01, xf23, xf45, xf67, xf89));
        uint4 q;
        [branch] if (s1 == s0 + 8u) {
            q = tiled.Load4(s0);
        } else {
            q = uint4(tiled.Load2(s0), tiled.Load2(s1));
        }
        out_bytes.Store4(dst, q);
    } else {
        out_bytes.Store2(dst, tiled.Load2(s0));
    }
}

groupshared uint4 g_tile16[8][33];

[numthreads(32, 8, 1)]
void main_bpe16(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID, uint3 id : SV_DispatchThreadID) {
    uint width = width_height & 0xFFFFu;
    uint height = width_height >> 16;
    uint bw_log2 = (packed_meta >> 8) & 0xFFu;
    uint bh_log2 = (packed_meta >> 16) & 0xFFu;
    uint block_log2 = packed_meta >> 24;
    uint blocks_per_row = blocks_xor & 0xFFFFu;
    uint xor_base = blocks_xor >> 16;
    uint tail_x = tail_xy & 0xFFFFu;
    uint tail_y = tail_xy >> 16;

    uint x0 = xf01 & 0xFFFFu;
    uint x1 = xf01 >> 16;
    uint y0 = yf01 & 0xFFFFu;
    uint y1 = yf01 >> 16;
    bool is_s = (x0 == 64u && x1 == 128u && y0 == 16u && y1 == 32u);
    bool is_dz = (x0 == 16u && x1 == 64u && y0 == 32u && y1 == 128u);

    // Uniform fast path: 16 threads read one contiguous 256 B 4x4 micro-tile
    // from PCIe/sysmem upload memory into LDS, then write coalesced linear rows.
    [branch] if ((tail_x & 3u) == 0u && (tail_y & 3u) == 0u
                 && bw_log2 >= 2u && bh_log2 >= 2u && (is_s || is_dz)) {
        uint tid = gtid.y * 32u + gtid.x;
        uint tile = tid >> 4;
        uint lane = tid & 15u;
        uint tx_tile = tile & 7u;
        uint ty_tile = tile >> 3;
        uint lx = is_s ? (lane >> 2) : ((lane & 1u) | ((lane >> 1) & 2u));
        uint ly = is_s ? (lane & 3u) : (((lane >> 1) & 1u) | ((lane >> 2) & 2u));
        uint rx = gid.x * 32u + tx_tile * 4u + lx;
        uint ry = gid.y * 8u  + ty_tile * 4u + ly;

        uint bx_t = gid.x * 32u + tx_tile * 4u + tail_x;
        uint by_t = gid.y * 8u  + ty_tile * 4u + tail_y;
        uint tile_base = (((by_t >> bh_log2) * blocks_per_row + (bx_t >> bw_log2)) << block_log2)
                       + (xor_base ^ fold_axis_hi(by_t, yf23, yf45, yf67, yf89)
                                   ^ fold_axis_hi(bx_t, xf23, xf45, xf67, xf89));
        uint4 v = uint4(0u, 0u, 0u, 0u);
        if (rx < width && ry < height) {
            v = tiled.Load4(tile_base + lane * 16u);
        }
        g_tile16[ty_tile * 4u + ly][tx_tile * 4u + lx] = v;
        GroupMemoryBarrierWithGroupSync();

        if (id.x < width && id.y < height) {
            out_bytes.Store4(id.y * row_pitch + id.x * 16u, g_tile16[gtid.y][gtid.x]);
        }
        return;
    }

    if (id.x >= width || id.y >= height) {
        return;
    }
    uint tx = id.x + tail_x;
    uint ty = id.y + tail_y;
    uint src = (((ty >> bh_log2) * blocks_per_row + (tx >> bw_log2)) << block_log2)
             + (xor_base ^ fold_axis_full(ty, yf01, yf23, yf45, yf67, yf89)
                         ^ fold_axis_full(tx, xf01, xf23, xf45, xf67, xf89));
    uint dst = id.y * row_pitch + id.x * 16u;
    out_bytes.Store4(dst, tiled.Load4(src));
}
"#;

const MULTI_SHADER: &str = r#"
cbuffer MultiParams : register(b0) {
    uint packed_meta;
    uint xor_count;
    uint xf89;
    uint yf89;
    uint xf01;
    uint xf23;
    uint xf45;
    uint xf67;
    uint yf01;
    uint yf23;
    uint yf45;
    uint yf67;
    uint4 mip_a[6];
    uint4 mip_b[3];
};
ByteAddressBuffer tiled : register(t0);
RWByteAddressBuffer out_bytes : register(u0);

uint fold_axis_hi(uint c, uint f23, uint f45, uint f67, uint f89) {
    uint acc = 0u;
    acc ^= ((c & 4u)   != 0u) ? (f23 & 0xFFFFu) : 0u;
    acc ^= ((c & 8u)   != 0u) ? (f23 >> 16)     : 0u;
    acc ^= ((c & 16u)  != 0u) ? (f45 & 0xFFFFu) : 0u;
    acc ^= ((c & 32u)  != 0u) ? (f45 >> 16)     : 0u;
    acc ^= ((c & 64u)  != 0u) ? (f67 & 0xFFFFu) : 0u;
    acc ^= ((c & 128u) != 0u) ? (f67 >> 16)     : 0u;
    acc ^= ((c & 256u) != 0u) ? (f89 & 0xFFFFu) : 0u;
    acc ^= ((c & 512u) != 0u) ? (f89 >> 16)     : 0u;
    return acc;
}

uint fold_axis_full(uint c, uint f01, uint f23, uint f45, uint f67, uint f89) {
    uint acc = fold_axis_hi(c, f23, f45, f67, f89);
    acc ^= ((c & 1u) != 0u) ? (f01 & 0xFFFFu) : 0u;
    acc ^= ((c & 2u) != 0u) ? (f01 >> 16)     : 0u;
    return acc;
}

void detile_strip_bpe4(
    uint x, uint y, uint width, uint row_pitch_b,
    uint src_base, uint dst_base,
    uint bw_log2, uint bh_log2, uint block_log2,
    uint blocks_per_row, uint xor_base, uint tail_x, uint tail_y
) {
    uint tx = x + tail_x;
    uint ty = y + tail_y;
    uint y_xor = xor_base ^ fold_axis_full(ty, yf01, yf23, yf45, yf67, yf89);
    uint row_blocks = (ty >> bh_log2) * blocks_per_row;
    uint x0 = xf01 & 0xFFFFu;
    uint x1 = xf01 >> 16;
    uint dst = dst_base + y * row_pitch_b + x * 4u;

    uint s0 = 0u, s1 = 0u, s2 = 0u, s3 = 0u;
    [branch] if ((tail_x & 3u) == 0u && bw_log2 >= 2u) {
        uint block_base = src_base + ((row_blocks + (tx >> bw_log2)) << block_log2);
        uint off0 = y_xor ^ fold_axis_hi(tx, xf23, xf45, xf67, xf89);
        s0 = block_base + off0;
        [branch] if (x + 3u < width && (off0 & (x0 | x1)) == 0u) {
            [branch] if (x0 == 4u && x1 == 8u) {
                out_bytes.Store4(dst, tiled.Load4(s0));
                return;
            } else [branch] if (x0 == 4u && x1 == 16u) {
                out_bytes.Store4(dst, uint4(tiled.Load2(s0), tiled.Load2(s0 + 16u)));
                return;
            }
        }
        s1 = block_base + (off0 ^ x0);
        s2 = block_base + (off0 ^ x1);
        s3 = block_base + (off0 ^ x0 ^ x1);
    } else {
        uint tx1 = tx + 1u;
        uint tx2 = tx + 2u;
        uint tx3 = tx + 3u;
        s0 = src_base + ((row_blocks + (tx  >> bw_log2)) << block_log2)
           + (y_xor ^ fold_axis_full(tx,  xf01, xf23, xf45, xf67, xf89));
        s1 = src_base + ((row_blocks + (tx1 >> bw_log2)) << block_log2)
           + (y_xor ^ fold_axis_full(tx1, xf01, xf23, xf45, xf67, xf89));
        s2 = src_base + ((row_blocks + (tx2 >> bw_log2)) << block_log2)
           + (y_xor ^ fold_axis_full(tx2, xf01, xf23, xf45, xf67, xf89));
        s3 = src_base + ((row_blocks + (tx3 >> bw_log2)) << block_log2)
           + (y_xor ^ fold_axis_full(tx3, xf01, xf23, xf45, xf67, xf89));
    }

    [branch] if (x + 3u < width) {
        uint4 v;
        [branch] if (s1 == s0 + 4u && s2 == s0 + 8u && s3 == s0 + 12u) {
            v = tiled.Load4(s0);
        } else [branch] if (s1 == s0 + 4u && s3 == s2 + 4u) {
            v = uint4(tiled.Load2(s0), tiled.Load2(s2));
        } else {
            v = uint4(tiled.Load(s0), tiled.Load(s1), tiled.Load(s2), tiled.Load(s3));
        }
        out_bytes.Store4(dst, v);
    } else {
        out_bytes.Store(dst, tiled.Load(s0));
        [branch] if (x + 1u < width) { out_bytes.Store(dst + 4u, tiled.Load(s1)); }
        [branch] if (x + 2u < width) { out_bytes.Store(dst + 8u, tiled.Load(s2)); }
    }
}

[numthreads(8, 8, 1)]
void main(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID) {
    uint wg = gid.x;
    [branch] if (wg >= mip_b[2].w) {
        return;
    }
    uint first = 0u;
    uint4 ma = mip_a[0];
    uint tb = mip_b[0].x;
    uint e0 = mip_b[0].y;
    if (wg >= e0) { first = e0; ma = mip_a[1]; tb = mip_b[0].z; }
    uint e1 = mip_b[0].w;
    if (wg >= e1) { first = e1; ma = mip_a[2]; tb = mip_b[1].x; }
    uint e2 = mip_b[1].y;
    if (wg >= e2) { first = e2; ma = mip_a[3]; tb = mip_b[1].z; }
    uint e3 = mip_b[1].w;
    if (wg >= e3) { first = e3; ma = mip_a[4]; tb = mip_b[2].x; }
    uint e4 = mip_b[2].y;
    if (wg >= e4) { first = e4; ma = mip_a[5]; tb = mip_b[2].z; }

    uint width = ma.z & 0xFFFFu;
    uint height = ma.z >> 16;
    uint cols = (width + 31u) >> 5;
    uint local_wg = wg - first;
    uint gy, gx;
    [branch] if ((cols & (cols - 1u)) == 0u) {
        gy = local_wg >> firstbithigh(cols);
        gx = local_wg & (cols - 1u);
    } else {
        gy = local_wg / cols;
        gx = local_wg - gy * cols;
    }
    uint x = (gx * 8u + gtid.x) * 4u;
    uint y = gy * 8u + gtid.y;
    [branch] if (x >= width || y >= height) {
        return;
    }

    uint bw_log2 = (packed_meta >> 8) & 0xFFu;
    uint bh_log2 = (packed_meta >> 16) & 0xFFu;
    uint block_log2 = packed_meta >> 24;
    uint xor_base = xor_count & 0xFFFFu;
    uint tail_x = tb & 0xFFu;
    uint tail_y = (tb >> 8) & 0xFFu;
    uint blocks_per_row = tb >> 16;

    detile_strip_bpe4(
        x, y, width, ma.w,
        ma.x, ma.y,
        bw_log2, bh_log2, block_log2,
        blocks_per_row, xor_base, tail_x, tail_y
    );
}

groupshared uint4 g_tile8[8][17];

[numthreads(16, 8, 1)]
void main_bpe8(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID) {
    uint wg = gid.x;
    [branch] if (wg >= mip_b[2].w) {
        return;
    }
    uint first = 0u;
    uint4 ma = mip_a[0];
    uint tb = mip_b[0].x;
    uint e0 = mip_b[0].y;
    if (wg >= e0) { first = e0; ma = mip_a[1]; tb = mip_b[0].z; }
    uint e1 = mip_b[0].w;
    if (wg >= e1) { first = e1; ma = mip_a[2]; tb = mip_b[1].x; }
    uint e2 = mip_b[1].y;
    if (wg >= e2) { first = e2; ma = mip_a[3]; tb = mip_b[1].z; }
    uint e3 = mip_b[1].w;
    if (wg >= e3) { first = e3; ma = mip_a[4]; tb = mip_b[2].x; }
    uint e4 = mip_b[2].y;
    if (wg >= e4) { first = e4; ma = mip_a[5]; tb = mip_b[2].z; }
    uint width = ma.z & 0xFFFFu;
    uint height = ma.z >> 16;
    uint cols = (width + 31u) >> 5;
    uint local_wg = gid.x - first;
    uint gy, gx;
    [branch] if ((cols & (cols - 1u)) == 0u) {
        gy = local_wg >> firstbithigh(cols);
        gx = local_wg & (cols - 1u);
    } else {
        gy = local_wg / cols;
        gx = local_wg - gy * cols;
    }
    uint bw_log2 = (packed_meta >> 8) & 0xFFu;
    uint bh_log2 = (packed_meta >> 16) & 0xFFu;
    uint block_log2 = packed_meta >> 24;
    uint xor_base = xor_count & 0xFFFFu;
    uint tail_x = tb & 0xFFu;
    uint tail_y = (tb >> 8) & 0xFFu;
    uint blocks_per_row = tb >> 16;

    uint x0 = xf01 & 0xFFFFu;
    uint x1 = xf01 >> 16;
    uint x2 = xf23 & 0xFFFFu;
    uint y0 = yf01 & 0xFFFFu;
    uint y1 = yf01 >> 16;
    bool is_s = (x0 == 8u && x1 == 64u && x2 == 128u && y0 == 16u && y1 == 32u);
    bool is_d = (x0 == 8u && x1 == 32u && x2 == 64u  && y0 == 16u && y1 == 128u);
    bool is_z = (x0 == 8u && x1 == 32u && x2 == 128u && y0 == 16u && y1 == 64u);

    // Uniform fast path: 128 threads read 8 contiguous 256 B (8x4) micro-tiles
    // from PCIe/sysmem upload memory into LDS, then write coalesced linear rows.
    [branch] if ((tail_x & 7u) == 0u && (tail_y & 3u) == 0u
                 && bw_log2 >= 3u && bh_log2 >= 2u && (is_s || is_d || is_z)) {
        uint tid = gtid.y * 16u + gtid.x;
        uint tile = tid >> 4;
        uint lane = tid & 15u;
        uint tx_tile = tile & 3u;
        uint ty_tile = tile >> 2;
        uint ly = is_s ? (lane & 3u)
                : is_d ? ((lane & 1u) | ((lane >> 2) & 2u))
                       : ((lane & 1u) | ((lane >> 1) & 2u));
        uint lx_pair = is_s ? (lane >> 2)
                     : is_d ? ((lane >> 1) & 3u)
                            : (((lane >> 1) & 1u) | ((lane >> 2) & 2u));
        uint rx = gx * 32u + tx_tile * 8u + lx_pair * 2u;
        uint ry = gy * 8u  + ty_tile * 4u + ly;

        uint bx_t = gx * 32u + tx_tile * 8u + tail_x;
        uint by_t = gy * 8u  + ty_tile * 4u + tail_y;
        uint tile_base = ma.x
                       + (((by_t >> bh_log2) * blocks_per_row + (bx_t >> bw_log2)) << block_log2)
                       + (xor_base ^ fold_axis_hi(by_t, yf23, yf45, yf67, yf89)
                                   ^ fold_axis_hi(bx_t, xf23, xf45, xf67, xf89));
        uint4 v = uint4(0u, 0u, 0u, 0u);
        if (rx < width && ry < height) {
            uint src = tile_base + lane * 16u;
            v = (rx + 1u < width) ? tiled.Load4(src) : uint4(tiled.Load2(src), 0u, 0u);
        }
        g_tile8[ty_tile * 4u + ly][tx_tile * 4u + lx_pair] = v;
        GroupMemoryBarrierWithGroupSync();

        uint wx = (gx * 16u + gtid.x) * 2u;
        uint wy = gy * 8u + gtid.y;
        if (wx < width && wy < height) {
            uint dst = ma.y + wy * ma.w + wx * 8u;
            uint4 q = g_tile8[gtid.y][gtid.x];
            if (wx + 1u < width) {
                out_bytes.Store4(dst, q);
            } else {
                out_bytes.Store2(dst, q.xy);
            }
        }
        return;
    }

    uint x = (gx * 16u + gtid.x) * 2u;
    uint y = gy * 8u + gtid.y;
    [branch] if (x >= width || y >= height) {
        return;
    }

    uint tx = x + tail_x;
    uint ty = y + tail_y;
    uint y_xor = xor_base ^ fold_axis_full(ty, yf01, yf23, yf45, yf67, yf89);
    uint row_blocks = (ty >> bh_log2) * blocks_per_row;
    uint dst = ma.y + y * ma.w + x * 8u;

    // For bpe == 8, MICRO_S/D/Z all place bx(0) at address bit 3 (`+8 B`), so
    // any even aligned pair inside a block is always a single contiguous 16 B Load4.
    [branch] if ((tail_x & 1u) == 0u && bw_log2 >= 1u && x + 1u < width) {
        uint block_base = ma.x + ((row_blocks + (tx >> bw_log2)) << block_log2);
        uint off0 = y_xor ^ fold_axis_hi(tx, xf23, xf45, xf67, xf89)
                          ^ (((tx & 2u) != 0u) ? (xf01 >> 16) : 0u);
        out_bytes.Store4(dst, tiled.Load4(block_base + off0));
        return;
    }

    uint s0 = ma.x + ((row_blocks + (tx >> bw_log2)) << block_log2)
            + (y_xor ^ fold_axis_full(tx, xf01, xf23, xf45, xf67, xf89));
    [branch] if (x + 1u < width) {
        uint tx1 = tx + 1u;
        uint s1 = ma.x + ((row_blocks + (tx1 >> bw_log2)) << block_log2)
                + (y_xor ^ fold_axis_full(tx1, xf01, xf23, xf45, xf67, xf89));
        uint4 q;
        [branch] if (s1 == s0 + 8u) {
            q = tiled.Load4(s0);
        } else {
            q = uint4(tiled.Load2(s0), tiled.Load2(s1));
        }
        out_bytes.Store4(dst, q);
    } else {
        out_bytes.Store2(dst, tiled.Load2(s0));
    }
}

groupshared uint4 g_tile16[8][33];

[numthreads(32, 8, 1)]
void main_bpe16(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID) {
    uint wg = gid.x;
    [branch] if (wg >= mip_b[2].w) {
        return;
    }
    uint first = 0u;
    uint4 ma = mip_a[0];
    uint tb = mip_b[0].x;
    uint e0 = mip_b[0].y;
    if (wg >= e0) { first = e0; ma = mip_a[1]; tb = mip_b[0].z; }
    uint e1 = mip_b[0].w;
    if (wg >= e1) { first = e1; ma = mip_a[2]; tb = mip_b[1].x; }
    uint e2 = mip_b[1].y;
    if (wg >= e2) { first = e2; ma = mip_a[3]; tb = mip_b[1].z; }
    uint e3 = mip_b[1].w;
    if (wg >= e3) { first = e3; ma = mip_a[4]; tb = mip_b[2].x; }
    uint e4 = mip_b[2].y;
    if (wg >= e4) { first = e4; ma = mip_a[5]; tb = mip_b[2].z; }
    uint width = ma.z & 0xFFFFu;
    uint height = ma.z >> 16;
    uint cols = (width + 31u) >> 5;
    uint local_wg = gid.x - first;
    uint gy, gx;
    [branch] if ((cols & (cols - 1u)) == 0u) {
        gy = local_wg >> firstbithigh(cols);
        gx = local_wg & (cols - 1u);
    } else {
        gy = local_wg / cols;
        gx = local_wg - gy * cols;
    }
    uint bw_log2 = (packed_meta >> 8) & 0xFFu;
    uint bh_log2 = (packed_meta >> 16) & 0xFFu;
    uint block_log2 = packed_meta >> 24;
    uint xor_base = xor_count & 0xFFFFu;
    uint tail_x = tb & 0xFFu;
    uint tail_y = (tb >> 8) & 0xFFu;
    uint blocks_per_row = tb >> 16;

    uint x0 = xf01 & 0xFFFFu;
    uint x1 = xf01 >> 16;
    uint y0 = yf01 & 0xFFFFu;
    uint y1 = yf01 >> 16;
    bool is_s = (x0 == 64u && x1 == 128u && y0 == 16u && y1 == 32u);
    bool is_dz = (x0 == 16u && x1 == 64u && y0 == 32u && y1 == 128u);

    // Uniform fast path: 16 threads read one contiguous 256 B 4x4 micro-tile
    // from PCIe/sysmem upload memory into LDS, then write coalesced linear rows.
    [branch] if ((tail_x & 3u) == 0u && (tail_y & 3u) == 0u
                 && bw_log2 >= 2u && bh_log2 >= 2u && (is_s || is_dz)) {
        uint tid = gtid.y * 32u + gtid.x;
        uint tile = tid >> 4;
        uint lane = tid & 15u;
        uint tx_tile = tile & 7u;
        uint ty_tile = tile >> 3;
        uint lx = is_s ? (lane >> 2) : ((lane & 1u) | ((lane >> 1) & 2u));
        uint ly = is_s ? (lane & 3u) : (((lane >> 1) & 1u) | ((lane >> 2) & 2u));
        uint rx = gx * 32u + tx_tile * 4u + lx;
        uint ry = gy * 8u  + ty_tile * 4u + ly;

        uint bx_t = gx * 32u + tx_tile * 4u + tail_x;
        uint by_t = gy * 8u  + ty_tile * 4u + tail_y;
        uint tile_base = ma.x
                       + (((by_t >> bh_log2) * blocks_per_row + (bx_t >> bw_log2)) << block_log2)
                       + (xor_base ^ fold_axis_hi(by_t, yf23, yf45, yf67, yf89)
                                   ^ fold_axis_hi(bx_t, xf23, xf45, xf67, xf89));
        uint4 v = uint4(0u, 0u, 0u, 0u);
        if (rx < width && ry < height) {
            v = tiled.Load4(tile_base + lane * 16u);
        }
        g_tile16[ty_tile * 4u + ly][tx_tile * 4u + lx] = v;
        GroupMemoryBarrierWithGroupSync();

        uint wx = gx * 32u + gtid.x;
        uint wy = gy * 8u  + gtid.y;
        if (wx < width && wy < height) {
            out_bytes.Store4(ma.y + wy * ma.w + wx * 16u, g_tile16[gtid.y][gtid.x]);
        }
        return;
    }

    uint x = gx * 32u + gtid.x;
    uint y = gy * 8u + gtid.y;
    if (x >= width || y >= height) {
        return;
    }
    uint tx = x + tail_x;
    uint ty = y + tail_y;
    uint src = ma.x
             + (((ty >> bh_log2) * blocks_per_row + (tx >> bw_log2)) << block_log2)
             + (xor_base ^ fold_axis_full(ty, yf01, yf23, yf45, yf67, yf89)
                         ^ fold_axis_full(tx, xf01, xf23, xf45, xf67, xf89));
    uint dst = ma.y + y * ma.w + x * 16u;
    out_bytes.Store4(dst, tiled.Load4(src));
}
"#;

/// Console pipe/packer topology (`GB_ADDR_CONFIG`) governing GFX10.3 XOR modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pipes {
    /// Xbox Series X: 32 pipes (`pipes_log2 = 5`), 8 packers (`packers_log2 = 3`).
    SeriesX,
    /// Xbox Series S: 8 pipes (`pipes_log2 = 3`), 4 packers (`packers_log2 = 2`).
    SeriesS,
}

impl Pipes {
    const fn for_console(console: Console) -> Self {
        match console {
            Console::SeriesX => Self::SeriesX,
            Console::SeriesS => Self::SeriesS,
        }
    }

    const fn pipes_log2(self) -> u32 {
        match self {
            Self::SeriesX => 5,
            Self::SeriesS => 3,
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::SeriesX => 0,
            Self::SeriesS => 1,
        }
    }
}

/// Transposed intra-block XOR masks per coordinate bit (up to 64 KiB block).
/// Thin GFX10.3 RB+ equations reference at most `x(9)`, `y(8)`, and `z(2)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Flips {
    x: [u16; 10],
    y: [u16; 10],
    z: [u16; 3],
}

const fn bx(bit: u32) -> u64 {
    1u64 << bit
}

const fn by(bit: u32) -> u64 {
    1u64 << (16 + bit)
}

const fn bz(bit: u32) -> u64 {
    1u64 << (32 + bit)
}

/// 256-byte thin Standard micro-tile (`GFX10_SW_256_S_RBPLUS`), by `element_log2` (0..=4).
const MICRO_S: [[u64; 8]; 5] = [
    [bx(0), bx(1), bx(2), bx(3), by(0), by(1), by(2), by(3)],
    [0,     bx(0), bx(1), bx(2), by(0), by(1), by(2), bx(3)],
    [0,     0,     bx(0), bx(1), by(0), by(1), by(2), bx(2)],
    [0,     0,     0,     bx(0), by(0), by(1), bx(1), bx(2)],
    [0,     0,     0,     0,     by(0), by(1), bx(0), bx(1)],
];

/// 256-byte thin Display micro-tile (`GFX10_SW_256_D_RBPLUS`), by `element_log2` (0..=4).
const MICRO_D: [[u64; 8]; 5] = [
    [bx(0), bx(1), bx(2), by(1), by(0), by(2), bx(3), by(3)],
    [0,     bx(0), bx(1), bx(2), by(0), by(1), by(2), bx(3)],
    [0,     0,     bx(0), bx(1), by(0), by(1), bx(2), by(2)],
    [0,     0,     0,     bx(0), by(0), bx(1), bx(2), by(1)],
    [0,     0,     0,     0,     bx(0), by(0), bx(1), by(1)],
];

/// 256-byte thin Z-order micro-tile (`GFX10_SW_64K_Z_X_1xaa_RBPLUS`), by `element_log2` (0..=4).
const MICRO_Z: [[u64; 8]; 5] = [
    [bx(0), by(0), bx(1), by(1), bx(2), by(2), bx(3), by(3)],
    [0,     bx(0), by(0), bx(1), by(1), bx(2), by(2), bx(3)],
    [0,     0,     bx(0), by(0), bx(1), by(1), bx(2), by(2)],
    [0,     0,     0,     bx(0), by(0), bx(1), by(1), bx(2)],
    [0,     0,     0,     0,     bx(0), by(0), bx(1), by(1)],
];

/// Upper address bits `8..16` for thin non-XOR modes (`SW_4KB_S/D`, `SW_64KB_S/D`).
const UPPER_NON_XOR: [[u64; 8]; 5] = [
    [by(4), bx(4), by(5), bx(5), by(6), bx(6), by(7), bx(7)],
    [by(3), bx(4), by(4), bx(5), by(5), bx(6), by(6), bx(7)],
    [by(3), bx(3), by(4), bx(4), by(5), bx(5), by(6), bx(6)],
    [by(2), bx(3), by(3), bx(4), by(4), bx(5), by(5), bx(6)],
    [by(2), bx(2), by(3), bx(3), by(4), bx(4), by(5), bx(5)],
];

/// Upper address bits `8..16` for `SW_64KB_S_T` / `SW_64KB_D_T` (`[Pipes][element_log2]`).
const UPPER_64K_T: [[[u64; 8]; 5]; 2] = [
    // Series X (32 pipes, 8 packers)
    [
        [by(4), bx(4), by(5) | bx(7), bx(5) | by(7), bx(6) | by(6), bx(6), by(7), bx(7)],
        [by(3), bx(4), by(4) | bx(7), bx(5) | by(6), by(5) | bx(6), bx(6), by(6), bx(7)],
        [by(3), bx(3), by(4) | bx(6), bx(4) | by(6), bx(5) | by(5), bx(5), by(6), bx(6)],
        [by(2), bx(3), by(3) | bx(6), bx(4) | by(5), by(4) | bx(5), bx(5), by(5), bx(6)],
        [by(2), bx(2), by(3) | bx(5), bx(3) | by(5), bx(4) | by(4), bx(4), by(5), bx(5)],
    ],
    // Series S (8 pipes, 4 packers)
    [
        [by(4) | bx(6), bx(4) | by(6), bx(5) | by(5), bx(5), by(6), bx(6), by(7), bx(7)],
        [by(3) | bx(6), bx(4) | by(5), by(4) | bx(5), bx(5), by(5), bx(6), by(6), bx(7)],
        [by(3) | bx(5), bx(3) | by(5), bx(4) | by(4), bx(4), by(5), bx(5), by(6), bx(6)],
        [by(2) | bx(5), bx(3) | by(4), by(3) | bx(4), bx(4), by(4), bx(5), by(5), bx(6)],
        [by(2) | bx(4), bx(2) | by(4), bx(3) | by(3), bx(3), by(4), bx(4), by(5), bx(5)],
    ],
];

/// Upper address bits `8..12` for `SW_4KB_S_X` / `SW_4KB_D_X` (`[Pipes][element_log2]`).
const UPPER_4K_X: [[[u64; 4]; 5]; 2] = [
    // Series X (32 pipes, 8 packers)
    [
        [by(4) | bx(7), bx(4) | by(7), bz(2) | by(5) | bx(6), bz(1) | bx(5) | by(6)],
        [by(3) | bx(7), bx(4) | by(6), bz(2) | by(4) | bx(6), bz(1) | bx(5) | by(5)],
        [by(3) | bx(6), bx(3) | by(6), bz(2) | by(4) | bx(5), bz(1) | bx(4) | by(5)],
        [by(2) | bx(6), bx(3) | by(5), bz(2) | by(3) | bx(5), bz(1) | bx(4) | by(4)],
        [by(2) | bx(5), bx(2) | by(5), bz(2) | by(3) | bx(4), bz(1) | bx(3) | by(4)],
    ],
    // Series S (8 pipes, 4 packers)
    [
        [by(4) | bx(6), bz(1) | bx(4) | by(6), bz(0) | bx(5) | by(5), bx(5)],
        [by(3) | bx(6), bz(1) | bx(4) | by(5), bz(0) | by(4) | bx(5), bx(5)],
        [by(3) | bx(5), bz(1) | bx(3) | by(5), bz(0) | bx(4) | by(4), bx(4)],
        [by(2) | bx(5), bz(1) | bx(3) | by(4), bz(0) | by(3) | bx(4), bx(4)],
        [by(2) | bx(4), bz(1) | bx(2) | by(4), bz(0) | bx(3) | by(3), bx(3)],
    ],
];

/// Upper address bits `8..16` for `SW_64KB_S_X` / `SW_64KB_D_X` (`[Pipes][element_log2]`).
const UPPER_64K_X: [[[u64; 8]; 5]; 2] = [
    // Series X (32 pipes, 8 packers)
    [
        [by(4) | bx(8), bx(4) | by(8), bz(2) | by(5) | bx(7), bz(1) | bx(5) | by(7), bz(0) | bx(6) | by(6), bx(6), by(7), bx(7)],
        [by(3) | bx(8), bx(4) | by(7), bz(2) | by(4) | bx(7), bz(1) | bx(5) | by(6), bz(0) | by(5) | bx(6), bx(6), by(6), bx(7)],
        [by(3) | bx(7), bx(3) | by(7), bz(2) | by(4) | bx(6), bz(1) | bx(4) | by(6), bz(0) | bx(5) | by(5), bx(5), by(6), bx(6)],
        [by(2) | bx(7), bx(3) | by(6), bz(2) | by(3) | bx(6), bz(1) | bx(4) | by(5), bz(0) | by(4) | bx(5), bx(5), by(5), bx(6)],
        [by(2) | bx(6), bx(2) | by(6), bz(2) | by(3) | bx(5), bz(1) | bx(3) | by(5), bz(0) | bx(4) | by(4), bx(4), by(5), bx(5)],
    ],
    // Series S (8 pipes, 4 packers)
    [
        [by(4) | bx(6), bz(1) | bx(4) | by(6), bz(0) | bx(5) | by(5), bx(5), by(6), bx(6), by(7), bx(7)],
        [by(3) | bx(6), bz(1) | bx(4) | by(5), bz(0) | by(4) | bx(5), bx(5), by(5), bx(6), by(6), bx(7)],
        [by(3) | bx(5), bz(1) | bx(3) | by(5), bz(0) | bx(4) | by(4), bx(4), by(5), bx(5), by(6), bx(6)],
        [by(2) | bx(5), bz(1) | bx(3) | by(4), bz(0) | by(3) | bx(4), bx(4), by(4), bx(5), by(5), bx(6)],
        [by(2) | bx(4), bz(1) | bx(2) | by(4), bz(0) | bx(3) | by(3), bx(3), by(4), bx(4), by(5), bx(5)],
    ],
];

/// Upper address bits `8..16` for `SW_64KB_Z_X` (`[Pipes][element_log2]`).
const UPPER_64K_Z_X: [[[u64; 8]; 5]; 2] = [
    // Series X (32 pipes, 8 packers)
    [
        [by(4) | bx(7) | by(7), bz(1) | bx(4) | by(4), bz(0) | by(5) | bx(6), bx(5) | by(6),         bx(6) | by(6), by(6), bx(7), by(7) | bx(8)],
        [by(4) | bx(7) | by(7), bz(1) | bx(4) | by(4), bz(0) | by(5) | bx(6), bx(5) | by(6),         bx(6) | by(6), by(3), by(6), bx(7) | by(7)],
        [by(4) | bx(7) | by(7), bz(1) | bx(4) | by(4), bz(0) | by(5) | bx(6), bx(5) | by(6),         bx(6) | by(6), bx(3), by(3), by(6) | bx(7)],
        [by(4) | bx(7) | by(7), bz(2) | bx(4) | by(4), bz(1) | by(5) | bx(6), bz(0) | bx(5) | by(6), bx(6) | by(6), by(2), bx(3), by(3) | bx(7)],
        [by(4) | bx(7) | by(7), bz(2) | bx(4) | by(4), bz(1) | by(5) | bx(6), bz(0) | bx(5) | by(6), bx(3) | by(6), bx(2), by(2), by(3) | bx(6)],
    ],
    // Series S (8 pipes, 4 packers)
    [
        [by(4) | bx(6) | by(6), bz(1) | bx(4) | by(4), bz(0) | bx(5) | by(5), bx(5), bx(6), by(6) | bx(9), bx(7) | by(8), by(7) | bx(8)],
        [by(4) | bx(6) | by(6), bz(1) | bx(4) | by(4), bz(0) | bx(5) | by(5), by(3), bx(5), bx(6) | by(8), by(6) | bx(8), bx(7) | by(7)],
        [by(4) | bx(6) | by(6), bz(1) | bx(4) | by(4), bz(0) | bx(5) | by(5), bx(3), by(3), bx(5) | by(8), bx(6) | by(7), by(6) | bx(7)],
        [by(4) | bx(6) | by(6), bz(1) | bx(4) | by(4), bz(0) | bx(5) | by(5), by(2), bx(3), by(3) | bx(7), bx(5) | by(7), bx(6) | by(6)],
        [by(4) | bx(6) | by(6), bz(1) | bx(4) | by(4), bz(0) | bx(5) | by(5), bx(2), by(2), bx(3) | by(7), by(3) | bx(6), bx(5) | by(6)],
    ],
];

/// Upper address bits `8..16` for `SW_64KB_R_X` (`[Pipes][element_log2]`).
const UPPER_64K_R_X: [[[u64; 8]; 5]; 2] = [
    // Series X (32 pipes, 8 packers)
    [
        [by(4) | bx(7) | by(7), bz(2) | bx(4) | by(4), bz(1) | by(5) | bx(6), bz(0) | bx(5) | by(6), bx(6) | bx(8) | by(8), by(6), bx(7), by(7) | bx(8)],
        [by(4) | bx(7) | by(7), bz(2) | bx(4) | by(4), bz(1) | by(5) | bx(6), bz(0) | bx(5) | by(6), bx(6) | bx(8) | by(8), by(3), by(6), bx(7) | by(7)],
        [by(4) | bx(7) | by(7), bz(2) | bx(4) | by(4), bz(1) | by(5) | bx(6), bz(0) | bx(5) | by(6), bx(6) | bx(8) | by(8), bx(3), by(3), by(6) | bx(7)],
        [by(4) | bx(7) | by(7), bz(2) | bx(4) | by(4), bz(1) | by(5) | bx(6), bz(0) | bx(5) | by(6), bx(6) | bx(8) | by(8), by(2), bx(3), by(3) | bx(7)],
        [by(4) | bx(7) | by(7), bz(2) | bx(4) | by(4), bz(1) | by(5) | bx(6), bz(0) | bx(5) | by(6), bx(3) | bx(8) | by(8), bx(2), by(2), by(3) | bx(6)],
    ],
    // Series S (8 pipes, 4 packers)
    UPPER_64K_Z_X[1],
];

const fn transpose_bits(micro: &[u64; 8], upper: &[u64]) -> Flips {
    let mut x = [0u16; 10];
    let mut y = [0u16; 10];
    let mut z = [0u16; 3];
    let mut bit = 0usize;
    while bit < 8 {
        let mut coords = micro[bit];
        while coords != 0 {
            let c = coords.trailing_zeros() as usize;
            let axis = c / 16;
            let idx = c % 16;
            let mask = 1u16 << bit;
            if axis == 0 && idx < 10 {
                x[idx] |= mask;
            } else if axis == 1 && idx < 10 {
                y[idx] |= mask;
            } else if axis == 2 && idx < 3 {
                z[idx] |= mask;
            }
            coords &= coords - 1;
        }
        bit += 1;
    }
    let mut u = 0usize;
    while u < upper.len() {
        let addr_bit = 8 + u;
        let mut coords = upper[u];
        while coords != 0 {
            let c = coords.trailing_zeros() as usize;
            let axis = c / 16;
            let idx = c % 16;
            let mask = 1u16 << addr_bit;
            if axis == 0 && idx < 10 {
                x[idx] |= mask;
            } else if axis == 1 && idx < 10 {
                y[idx] |= mask;
            } else if axis == 2 && idx < 3 {
                z[idx] |= mask;
            }
            coords &= coords - 1;
        }
        u += 1;
    }
    Flips { x, y, z }
}

fn pattern_flips(swizzle: Swizzle, element_log2: u32, pipes: Pipes) -> Option<Flips> {
    if element_log2 > 4 {
        return None;
    }
    let el = element_log2 as usize;
    let p = pipes.index();
    let (micro, upper): (&[u64; 8], &[u64]) = match swizzle {
        Swizzle::SW_256B_S => (&MICRO_S[el], &[]),
        Swizzle::SW_256B_D => (&MICRO_D[el], &[]),
        Swizzle::SW_4KB_S => (&MICRO_S[el], &UPPER_NON_XOR[el][..4]),
        Swizzle::SW_4KB_D => (&MICRO_D[el], &UPPER_NON_XOR[el][..4]),
        Swizzle::SW_64KB_S => (&MICRO_S[el], &UPPER_NON_XOR[el]),
        Swizzle::SW_64KB_D => (&MICRO_D[el], &UPPER_NON_XOR[el]),
        Swizzle::SW_64KB_S_T => (&MICRO_S[el], &UPPER_64K_T[p][el]),
        Swizzle::SW_64KB_D_T => (&MICRO_D[el], &UPPER_64K_T[p][el]),
        Swizzle::SW_4KB_S_X => (&MICRO_S[el], &UPPER_4K_X[p][el]),
        Swizzle::SW_4KB_D_X => (&MICRO_D[el], &UPPER_4K_X[p][el]),
        Swizzle::SW_64KB_Z_X => (&MICRO_Z[el], &UPPER_64K_Z_X[p][el]),
        Swizzle::SW_64KB_S_X => (&MICRO_S[el], &UPPER_64K_X[p][el]),
        Swizzle::SW_64KB_D_X => (&MICRO_D[el], &UPPER_64K_X[p][el]),
        Swizzle::SW_64KB_R_X => (
            if el == 0 { &MICRO_S[0] } else { &MICRO_D[el] },
            &UPPER_64K_R_X[p][el],
        ),
        _ => return None,
    };
    Some(transpose_bits(micro, upper))
}

/// Pipe and bank base swizzle (`pipeBankXor`) XORed into every block from
/// address bit 8 (256-byte pipe interleave), masked to the topology's valid
/// pipe and bank bits (`ComputeSurfaceAddrFromCoordMacroTiled`).
fn block_xor(swizzle: Swizzle, block_log2: u32, pipes: Pipes, pipe_bank_xor: u32) -> u32 {
    if !swizzle.xor() || block_log2 < 8 {
        return 0;
    }
    let p = pipes.pipes_log2();
    let banks = block_log2.saturating_sub(8 + p + 2).min(4);
    let mask = ((1u32 << p) - 1) | (((1u32 << banks) - 1) << (p + 2));
    ((pipe_bank_xor & mask) << 8) & ((1u32 << block_log2) - 1)
}

fn fold_z(flips_z: &[u16; 3], slice: u32) -> u32 {
    let mut acc = 0u32;
    for (bit, &mask) in flips_z.iter().enumerate() {
        if (slice >> bit) & 1 != 0 {
            acc ^= u32::from(mask);
        }
    }
    acc
}

fn pack_pair(lo: u16, hi: u16) -> u32 {
    u32::from(lo) | (u32::from(hi) << 16)
}

struct Pass {
    root: ID3D12RootSignature,
    pipeline: ID3D12PipelineState,
    pipeline_bpe8: ID3D12PipelineState,
    pipeline_bpe16: ID3D12PipelineState,
    multi_root: ID3D12RootSignature,
    multi_pipeline: ID3D12PipelineState,
    multi_pipeline_bpe8: ID3D12PipelineState,
    multi_pipeline_bpe16: ID3D12PipelineState,
}

static PASS: OnceLock<Option<Pass>> = OnceLock::new();

/// A scratch buffer is reused only after every command holding it finishes.
/// 16 MiB fits up to 4096x4096 BC7 mips without falling back to CPU detile.
const SCRATCH_BYTES: u64 = 16 * 1024 * 1024;
struct Scratch<T> {
    buffer: T,
    used: AtomicU64,
    frame: AtomicU64,
    idle_since: AtomicU64,
}
// A burst of high-detail textures used to allocate an unlimited number of
// default-heap buffers on storage workers, then release them on the next
// burst. Driver work there can block command recording for hundreds of ms.
// Keep a bounded, VRAM-aware reusable pool placed in `crate::heaps::Kind::Card`
// so burst capacity scales without WDDM creation/teardown stalls, and idle
// excess arenas return cleanly to the card buffer heap. Overflow is detiled on
// the requesting CPU worker, which already has the complete source data.
const SCRATCH_ARENAS_MAX: usize = 4;
const SCRATCH_ARENAS_TIGHT: usize = 3;
const SCRATCH_IDLE_MS: u64 = 10_000;

struct ScratchPool<T> {
    arenas: Vec<Arc<Scratch<T>>>,
    creating: bool,
}

impl<T> ScratchPool<T> {
    const fn new() -> Self {
        Self {
            arenas: Vec::new(),
            creating: false,
        }
    }
}

static SCRATCH: Mutex<ScratchPool<ID3D12Resource>> = Mutex::new(ScratchPool::new());

fn arena_limit_for(tight: bool, figures: Option<(crate::cardmem::Figures, u64)>) -> usize {
    match figures {
        Some((f, _)) if f.over_budget() => 1,
        Some((f, _)) if f.budget != 0 && f.used > f.target() => {
            if tight { 1 } else { 2 }
        }
        Some((f, threshold)) if tight && f.budget != 0 && f.used > threshold => 2,
        _ => {
            if tight {
                SCRATCH_ARENAS_TIGHT
            } else {
                SCRATCH_ARENAS_MAX
            }
        }
    }
}

fn current_arena_limit() -> usize {
    let tight = crate::cardmem::tight_budget();
    let figures = crate::cardmem::figures().map(|f| (f, crate::cardmem::compaction_threshold(f)));
    arena_limit_for(tight, figures)
}

fn output_buffer(
    bytes: u64,
    make: impl FnOnce(u64) -> Option<ID3D12Resource>,
) -> Option<(ID3D12Resource, u64, Arc<Scratch<ID3D12Resource>>)> {
    output_buffer_in(
        &SCRATCH,
        bytes,
        crate::frame::current(),
        current_arena_limit(),
        make,
    )
}

fn output_buffer_in<T: Clone>(
    scratch: &Mutex<ScratchPool<T>>,
    bytes: u64,
    frame: u64,
    limit: usize,
    make: impl FnOnce(u64) -> Option<T>,
) -> Option<(T, u64, Arc<Scratch<T>>)> {
    let len = bytes.checked_next_multiple_of(512)?;
    if len == 0 || len > SCRATCH_BYTES {
        return None;
    }
    let mut pool = scratch.lock().unwrap_or_else(|e| e.into_inner());
    // 1. Pack into an already-active arena from the same frame so same-frame
    //    mips share one retire hold and minimize state transitions.
    for arena in &pool.arenas {
        if Arc::strong_count(arena) > 1 && arena.frame.load(Ordering::Relaxed) == frame {
            let at = arena.used.load(Ordering::Relaxed);
            if at + len <= SCRATCH_BYTES {
                arena.used.store(at + len, Ordering::Relaxed);
                arena.idle_since.store(0, Ordering::Relaxed);
                return Some((arena.buffer.clone(), at, arena.clone()));
            }
        }
    }
    // 2. Prefer a retired idle arena over re-pinning an older in-flight arena.
    //    The pool is the only owner once all submitted work has retired; only
    //    this lock can hand out a new reservation on an idle arena.
    for arena in &pool.arenas {
        if Arc::strong_count(arena) == 1 {
            arena.used.store(len, Ordering::Relaxed);
            arena.frame.store(frame, Ordering::Relaxed);
            arena.idle_since.store(0, Ordering::Relaxed);
            return Some((arena.buffer.clone(), 0, arena.clone()));
        }
    }
    // 3. Grow up to the current VRAM-aware burst limit without holding the lock.
    if !pool.creating && pool.arenas.len() < limit {
        pool.creating = true;
        drop(pool);
        let buffer = make(SCRATCH_BYTES);
        let mut pool = scratch.lock().unwrap_or_else(|e| e.into_inner());
        pool.creating = false;
        let arena = Arc::new(Scratch {
            buffer: buffer?,
            used: AtomicU64::new(len),
            frame: AtomicU64::new(frame),
            idle_since: AtomicU64::new(0),
        });
        pool.arenas.push(arena.clone());
        return Some((arena.buffer.clone(), 0, arena));
    }
    // 4. Pool is at its limit (or another thread is growing it). Prefer arenas
    //    that are either current-frame, idle, or < 50% full so nearly-full older
    //    arenas retire cleanly instead of chain-pinning across frames; only fall
    //    back to re-pinning an older >=50%-full arena on single-arena tight-VRAM hosts.
    let mut best: Option<(usize, u64)> = None;
    for skip_nearly_full in [true, false] {
        for (i, arena) in pool.arenas.iter().enumerate() {
            let active = Arc::strong_count(arena) > 1;
            let at = if active {
                arena.used.load(Ordering::Relaxed)
            } else {
                0
            };
            let older = active && arena.frame.load(Ordering::Relaxed) != frame;
            if skip_nearly_full && older && at >= SCRATCH_BYTES / 2 {
                continue;
            }
            if at + len <= SCRATCH_BYTES && best.is_none_or(|(_, b_at)| at < b_at) {
                best = Some((i, at));
            }
        }
        if best.is_some() || limit > 1 {
            break;
        }
    }
    if let Some((i, at)) = best {
        let arena = &pool.arenas[i];
        arena.used.store(at + len, Ordering::Relaxed);
        arena.frame.store(frame, Ordering::Relaxed);
        arena.idle_since.store(0, Ordering::Relaxed);
        return Some((arena.buffer.clone(), at, arena.clone()));
    }
    None
}

/// Releases idle scratch arenas beyond the warm reserve (or all idle arenas
/// when VRAM is over budget). Called periodically off the hot streaming path.
pub(crate) fn trim_idle() {
    let figures = crate::cardmem::figures();
    let over_budget = figures.is_some_and(|f| f.over_budget());
    let limit = current_arena_limit();
    let keep = if over_budget { 0 } else { 1 };
    let dropped = trim_idle_in(&SCRATCH, crate::host::now_ms(), limit, keep, SCRATCH_IDLE_MS);
    drop(dropped);
}

fn trim_idle_in<T>(
    scratch: &Mutex<ScratchPool<T>>,
    now_ms: u64,
    limit: usize,
    keep: usize,
    idle_ms: u64,
) -> Vec<Arc<Scratch<T>>> {
    let mut dropped = Vec::new();
    let mut pool = scratch.lock().unwrap_or_else(|e| e.into_inner());
    let mut kept_idle = 0usize;
    let mut total_remaining = pool.arenas.len();
    let stamp = now_ms.max(1);
    pool.arenas.retain(|arena| {
        if Arc::strong_count(arena) > 1 {
            arena.idle_since.store(0, Ordering::Relaxed);
            return true;
        }
        let since = arena.idle_since.load(Ordering::Relaxed);
        if since == 0 {
            arena.idle_since.store(stamp, Ordering::Relaxed);
        }
        let over_limit = total_remaining > limit;
        let expired = since != 0 && stamp.saturating_sub(since) >= idle_ms;
        if keep == 0 || over_limit || (kept_idle >= keep && expired) {
            total_remaining -= 1;
            dropped.push(arena.clone());
            return false;
        }
        kept_idle += 1;
        true
    });
    dropped
}

fn pass() -> Option<&'static Pass> {
    PASS.get_or_init(|| {
        let made = make_pass();
        if let Err(e) = &made {
            tracing::warn!(error = %e, "GPU mip detile unavailable; using CPU detile");
        }
        made.ok()
    })
    .as_ref()
}

fn make_pass() -> windows::core::Result<Pass> {
    let host = crate::host::host().ok_or_else(windows::core::Error::empty)?;
    make_pass_for(&host.device)
}

fn rollback_scratch<T>(scratch: &Mutex<ScratchPool<T>>, arena: &Arc<Scratch<T>>, at: u64, len: u64) {
    let _pool = scratch.lock().unwrap_or_else(|e| e.into_inner());
    let _ = arena
        .used
        .compare_exchange(at + len, at, Ordering::Relaxed, Ordering::Relaxed);
}

fn make_pass_for(device: &ID3D12Device) -> windows::core::Result<Pass> {
    let single_params = [
        crate::host::root_param_constants(0, SINGLE_CONSTANTS),
        crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 0),
        crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
    ];
    let root = crate::host::root_signature_from_params(device, &single_params)?;
    let multi_params = [
        crate::host::root_param_constants(0, MULTI_CONSTANTS),
        crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 0),
        crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
    ];
    let multi_root = crate::host::root_signature_from_params(device, &multi_params)?;
    let single_code = crate::host::compile(SHADER, s!("main"), s!("cs_5_1"))?;
    let single_bpe8_code = crate::host::compile(SHADER, s!("main_bpe8"), s!("cs_5_1"))?;
    let single_bpe16_code = crate::host::compile(SHADER, s!("main_bpe16"), s!("cs_5_1"))?;
    let multi_code = crate::host::compile(MULTI_SHADER, s!("main"), s!("cs_5_1"))?;
    let multi_bpe8_code = crate::host::compile(MULTI_SHADER, s!("main_bpe8"), s!("cs_5_1"))?;
    let multi_bpe16_code = crate::host::compile(MULTI_SHADER, s!("main_bpe16"), s!("cs_5_1"))?;
    let make_pso = |sig: &ID3D12RootSignature, code: &[u8]| -> windows::core::Result<ID3D12PipelineState> {
        // SAFETY: `sig` and `code` live through pipeline creation.
        unsafe {
            device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(sig),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            })
        }
    };
    let pipeline = make_pso(&root, &single_code)?;
    let pipeline_bpe8 = make_pso(&root, &single_bpe8_code)?;
    let pipeline_bpe16 = make_pso(&root, &single_bpe16_code)?;
    let multi_pipeline = make_pso(&multi_root, &multi_code)?;
    let multi_pipeline_bpe8 = make_pso(&multi_root, &multi_bpe8_code)?;
    let multi_pipeline_bpe16 = make_pso(&multi_root, &multi_bpe16_code)?;
    Ok(Pass {
        root,
        pipeline,
        pipeline_bpe8,
        pipeline_bpe16,
        multi_root,
        multi_pipeline,
        multi_pipeline_bpe8,
        multi_pipeline_bpe16,
    })
}

/// Whether GPU detiling is on: `VICTORY_GPU_DETILE=0` (or `off`) is the
/// kill-switch and keeps every mip on the CPU detile path. Read once; the
/// switch is runtime-only and never enters a shader-cache key (the shaders
/// here are internal FXC `cs_5_1` helpers, not title pipelines).
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("VICTORY_GPU_DETILE"))
}

/// Whether GFX10 pipe/bank XOR swizzle modes and packed mip-tail GPU detiling
/// are enabled (`VICTORY_DETILE_GPU_XOR`, default on).
pub(crate) fn xor_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("VICTORY_DETILE_GPU_XOR"))
}

fn make_scratch(size: u64) -> Option<ID3D12Resource> {
    let host = crate::host::host()?;
    crate::heaps::buffer(
        &host.device,
        crate::heaps::Kind::Card,
        Pool::Streamed,
        size,
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    )
    .or_else(|| host.uav_buffer(Pool::Streamed, size))
}

/// Call after gameplay host initialization. A full-size reservation cannot
/// consume space in an active arena. Dropping it leaves the whole arena idle.
pub(crate) fn prewarm() {
    if !enabled() || crate::cardmem::figures().is_some_and(|f| f.over_budget()) || pass().is_none() {
        return;
    }
    drop(output_buffer_in(
        &SCRATCH,
        SCRATCH_BYTES,
        crate::frame::current(),
        1,
        make_scratch,
    ));
}

/// The source upload and scratch output must live until the mip send finishes.
#[derive(Clone)]
pub(crate) struct Prepared {
    pub raw: ID3D12Resource,
    pub raw_at: u64,
    raw_bytes: u32,
    pub output: ID3D12Resource,
    output_end: u64,
    _scratch: Arc<Scratch<ID3D12Resource>>,
    pub footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    params: SingleParams,
}

impl Prepared {
    pub(crate) fn scratch_hold(&self) -> impl Send + 'static {
        self._scratch.clone()
    }
}

// SAFETY: D3D12 resources are free-threaded; the source mapping is copied before publication.
unsafe impl Send for Prepared {}

fn required_source_bytes(layout: &Layout, mip: u32) -> Option<u64> {
    let m = layout.mips.get(mip as usize)?;
    if m.tail.is_some() {
        Some(layout.alignment)
    } else {
        u64::from(m.pitch)
            .checked_mul(u64::from(m.rows))?
            .checked_mul(u64::from(layout.desc.element_bytes))
    }
}

#[cfg(test)]
pub(crate) fn prepare(
    layout: &Layout,
    mip: u32,
    source: &[u8],
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    output_bytes: u64,
) -> Option<Prepared> {
    prepare_slice(layout, mip, 0, source, footprint, output_bytes)
}

pub(crate) fn prepare_slice(
    layout: &Layout,
    mip: u32,
    slice: u32,
    source: &[u8],
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    output_bytes: u64,
) -> Option<Prepared> {
    prepare_with_xor(layout, mip, slice, 0, source, footprint, output_bytes)
}

fn prepare_with_xor(
    layout: &Layout,
    mip: u32,
    slice: u32,
    pipe_bank_xor: u32,
    source: &[u8],
    mut footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    output_bytes: u64,
) -> Option<Prepared> {
    if !enabled() || !supports(layout, mip) {
        return None;
    }
    let need_src = required_source_bytes(layout, mip)?;
    let src_len = usize::try_from(need_src).ok()?;
    if source.len() < src_len || need_src > u64::from(u32::MAX) {
        return None;
    }
    let pipes = Pipes::for_console(crate::console::current());
    let params = parameters_for(
        layout,
        mip,
        footprint.Footprint.RowPitch,
        slice,
        pipes,
        pipe_bank_xor,
        xor_enabled(),
    )?;
    // The last row may omit trailing pitch padding. Check the shader's
    // actual stores against the same footprint we reserve and later copy.
    let row = u64::from(params.width()) * u64::from(params.bpe());
    let pitch = u64::from(params.row_pitch);
    let last = u64::from(params.height().checked_sub(1)?) * pitch;
    if row > pitch || last.checked_add(row)? > output_bytes {
        return None;
    }
    let scratch_len = output_bytes.checked_next_multiple_of(512)?;
    if scratch_len == 0 || scratch_len > SCRATCH_BYTES {
        return None;
    }
    if pass().is_none() {
        return None;
    }
    // Reserve scratch BEFORE upload_memory (rolling back `arena.used` if upload
    // fails) so mips exceeding SCRATCH_BYTES or full scratch arenas never trigger
    // wasted dedicated `OWN_UPLOAD` heap allocations.
    let (output, output_at, scratch) = output_buffer(output_bytes, make_scratch)?;
    if (output_at & 3) != 0 {
        rollback_scratch(&SCRATCH, &scratch, output_at, scratch_len);
        return None;
    }
    let Some((raw, raw_at, data)) = crate::texevents::upload_memory(need_src) else {
        rollback_scratch(&SCRATCH, &scratch, output_at, scratch_len);
        return None;
    };
    if (raw_at & 3) != 0 {
        rollback_scratch(&SCRATCH, &scratch, output_at, scratch_len);
        return None;
    }
    // SAFETY: upload_memory maps at least `src_len` writable bytes at `data`.
    unsafe { std::ptr::copy_nonoverlapping(source.as_ptr(), data, src_len) };
    footprint.Offset = output_at;
    Some(Prepared {
        raw,
        raw_at,
        raw_bytes: need_src as u32,
        output,
        output_end: output_at + output_bytes,
        _scratch: scratch,
        footprint,
        params,
    })
}

fn parameters_for(
    layout: &Layout,
    mip: u32,
    row_pitch: u32,
    slice: u32,
    pipes: Pipes,
    pipe_bank_xor: u32,
    xor_and_tail: bool,
) -> Option<SingleParams> {
    if !supports_with_xor_and_pipes(layout, mip, xor_and_tail, pipes) {
        return None;
    }
    if (row_pitch & 3) != 0 {
        return None;
    }
    let m = layout.mips.get(mip as usize)?;
    let width = u16::try_from(m.width).ok()?;
    let height = u16::try_from(m.height).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    let block_log2 = layout.desc.swizzle.block_log2()?;
    let element_log2 = layout.desc.element_bytes.trailing_zeros();
    let flips = pattern_flips(layout.desc.swizzle, element_log2, pipes)?;
    let (tail_x, tail_y, blocks_per_row) = match m.tail {
        Some(t) => {
            if t.z != 0
                || t.x.checked_add(m.width)? > layout.block[0]
                || t.y.checked_add(m.height)? > layout.block[1]
            {
                return None;
            }
            (u16::try_from(t.x).ok()?, u16::try_from(t.y).ok()?, 0u16)
        }
        None => {
            if m.pitch % layout.block[0] != 0 {
                return None;
            }
            let bpr = m.pitch / layout.block[0];
            (0u16, 0u16, u16::try_from(bpr).ok()?)
        }
    };
    let bw_log2 = layout.block[0].trailing_zeros();
    let bh_log2 = layout.block[1].trailing_zeros();
    let z_xor = fold_z(&flips.z, slice);
    let xor_base = block_xor(layout.desc.swizzle, block_log2, pipes, pipe_bank_xor) ^ z_xor;
    let xor_base = u16::try_from(xor_base).ok()?;
    let packed_meta = (layout.desc.element_bytes & 0xFF)
        | ((bw_log2 & 0xFF) << 8)
        | ((bh_log2 & 0xFF) << 16)
        | ((block_log2 & 0xFF) << 24);
    Some(SingleParams {
        width_height: pack_pair(width, height),
        row_pitch,
        packed_meta,
        blocks_xor: pack_pair(blocks_per_row, xor_base),
        tail_xy: pack_pair(tail_x, tail_y),
        xf89: pack_pair(flips.x[8], flips.x[9]),
        yf89: pack_pair(flips.y[8], flips.y[9]),
        _reserved: 0,
        xf01: pack_pair(flips.x[0], flips.x[1]),
        xf23: pack_pair(flips.x[2], flips.x[3]),
        xf45: pack_pair(flips.x[4], flips.x[5]),
        xf67: pack_pair(flips.x[6], flips.x[7]),
        yf01: pack_pair(flips.y[0], flips.y[1]),
        yf23: pack_pair(flips.y[2], flips.y[3]),
        yf45: pack_pair(flips.y[4], flips.y[5]),
        yf67: pack_pair(flips.y[6], flips.y[7]),
    })
}

// Runtime recording only, outside the manifest's VICTORY_ inputs.
fn batch_setting(value: Option<&str>) -> bool {
    !value.is_some_and(|v| {
        ["0", "off", "false", "no"]
            .iter()
            .any(|s| v.trim().eq_ignore_ascii_case(s))
    })
}

fn batch_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| batch_setting(std::env::var("VICTORY_BATCH_DETILE").ok().as_deref()))
}

enum Command<'s, 'a, O, D> {
    Transition(&'s [&'a D], D3D12_RESOURCE_STATES, D3D12_RESOURCE_STATES),
    BindPass,
    Dispatch(&'a D),
    Copy(&'a O),
}

/// Only detile dispatches move. They read immutable upload bytes and write
/// private scratch. All texture operations stay in the original wave order.
fn schedule_wave<'a, O, D: 'a>(
    ops: &'a [O],
    batch: bool,
    detile: impl Fn(&'a O) -> Option<&'a D>,
    region: impl Fn(&D) -> (usize, u64, u64),
    mut emit: impl FnMut(Command<'_, 'a, O, D>),
) {
    use Command::*;
    let common = D3D12_RESOURCE_STATE_COMMON;
    let uav = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
    let source = D3D12_RESOURCE_STATE_COPY_SOURCE;
    if batch && ops.len() > 1 {
        let mut arenas = smallvec::SmallVec::<[&D; SCRATCH_ARENAS_MAX]>::new();
        let mut spans = smallvec::SmallVec::<[(usize, u64, u64); 16]>::new();
        for d in ops.iter().filter_map(&detile) {
            let span = region(d);
            if !arenas.iter().any(|a| region(a).0 == span.0) {
                arenas.push(d);
            }
            spans.push(span);
        }
        // Allocation and queue order can differ across producers. Sort only
        // metadata, never the ops. Adjacent half-open ranges are independent.
        if arenas.is_empty() {
            for op in ops {
                emit(Copy(op));
            }
            return;
        }
        spans.sort_unstable();
        if spans
            .windows(2)
            .all(|w| w[0].0 != w[1].0 || w[0].2 <= w[1].1)
        {
            emit(Transition(&arenas, common, uav));
            emit(BindPass);
            for d in ops.iter().filter_map(&detile) {
                emit(Dispatch(d));
            }
            emit(Transition(&arenas, uav, source));
            for op in ops {
                emit(Copy(op));
            }
            emit(Transition(&arenas, source, common));
            return;
        }
    }
    // A reused reservation must be copied before another dispatch writes it.
    // Texture copies and transitions leave the compute pass bound.
    let mut bound_pass = false;
    for op in ops {
        if let Some(d) = detile(op) {
            emit(Transition(&[d], common, uav));
            if !bound_pass {
                emit(BindPass);
                bound_pass = true;
            }
            emit(Dispatch(d));
            emit(Transition(&[d], uav, source));
            emit(Copy(op));
            emit(Transition(&[d], source, common));
        } else {
            emit(Copy(op));
        }
    }
}

/// D3D12-independent description of a pending detile dispatch for multi-mip
/// batch coalescing.
#[derive(Clone, Copy, Debug)]
struct BatchInput {
    raw_id: usize,
    out_id: usize,
    raw_at: u64,
    raw_bytes: u32,
    out_at: u64,
    out_bytes: u32,
    params: SingleParams,
}

impl BatchInput {
    fn from_prepared(d: &Prepared) -> Self {
        let out_bytes = u32::try_from(d.output_end.saturating_sub(d.footprint.Offset))
            .unwrap_or(u32::MAX);
        Self {
            raw_id: d.raw.as_raw() as usize,
            out_id: d.output.as_raw() as usize,
            raw_at: d.raw_at,
            raw_bytes: d.raw_bytes,
            out_at: d.footprint.Offset,
            out_bytes,
            params: d.params,
        }
    }

    fn workgroups_1d(&self) -> Option<u32> {
        let (gx, gy) = self.params.workgroups_2d();
        let total = gx.checked_mul(gy)?;
        (total > 0 && total <= MULTI_MAX_WGS).then_some(total)
    }

    fn multi_eligible(&self) -> Option<u32> {
        if (self.raw_at & 3) != 0 || (self.out_at & 3) != 0 {
            return None;
        }
        if self.params.tail_x() > 255 || self.params.tail_y() > 255 {
            return None;
        }
        self.workgroups_1d()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PlannedDispatch {
    Single {
        index: usize,
    },
    Multi {
        raw_base: u64,
        out_base: u64,
        params: MultiParams,
        total_wgs: u32,
        indices: smallvec::SmallVec<[usize; MULTI_MAX_MIPS]>,
    },
}

/// Coalesces mutually independent pending detile dispatches into multi-mip
/// batches of up to `MULTI_MAX_MIPS` (6) mips sharing the same upload buffer,
/// scratch buffer, and swizzle signature. Singleton or ineligible items remain
/// compact 16-DWORD single-mip dispatches.
fn plan_dispatches(items: &[BatchInput]) -> Vec<PlannedDispatch> {
    if items.len() <= 1 {
        return (0..items.len())
            .map(|index| PlannedDispatch::Single { index })
            .collect();
    }
    let mut used = smallvec::SmallVec::<[bool; 32]>::from_elem(false, items.len());
    let mut plans = Vec::with_capacity(items.len());
    for i in 0..items.len() {
        if used[i] {
            continue;
        }
        let Some(wgs_i) = items[i].multi_eligible() else {
            used[i] = true;
            plans.push(PlannedDispatch::Single { index: i });
            continue;
        };
        let key = items[i].params.swizzle_key();
        let raw_id = items[i].raw_id;
        let out_id = items[i].out_id;
        let mut min_raw = items[i].raw_at;
        let Some(mut max_raw_end) = items[i].raw_at.checked_add(u64::from(items[i].raw_bytes))
        else {
            used[i] = true;
            plans.push(PlannedDispatch::Single { index: i });
            continue;
        };
        let mut min_out = items[i].out_at;
        let Some(mut max_out_end) = items[i].out_at.checked_add(u64::from(items[i].out_bytes))
        else {
            used[i] = true;
            plans.push(PlannedDispatch::Single { index: i });
            continue;
        };
        let mut total_wgs = wgs_i;
        let mut group = smallvec::SmallVec::<[usize; MULTI_MAX_MIPS]>::new();
        group.push(i);
        used[i] = true;

        for j in (i + 1)..items.len() {
            if group.len() == MULTI_MAX_MIPS {
                break;
            }
            if used[j] || items[j].raw_id != raw_id || items[j].out_id != out_id {
                continue;
            }
            if items[j].params.swizzle_key() != key {
                continue;
            }
            let Some(wgs_j) = items[j].multi_eligible() else {
                continue;
            };
            let Some(next_wgs) = total_wgs.checked_add(wgs_j) else {
                continue;
            };
            if next_wgs > MULTI_MAX_WGS {
                continue;
            }
            let Some(j_raw_end) = items[j].raw_at.checked_add(u64::from(items[j].raw_bytes))
            else {
                continue;
            };
            let Some(j_out_end) = items[j].out_at.checked_add(u64::from(items[j].out_bytes))
            else {
                continue;
            };
            let new_min_raw = min_raw.min(items[j].raw_at);
            let new_max_raw_end = max_raw_end.max(j_raw_end);
            let new_min_out = min_out.min(items[j].out_at);
            let new_max_out_end = max_out_end.max(j_out_end);
            if new_max_raw_end - new_min_raw > u64::from(u32::MAX)
                || new_max_out_end - new_min_out > u64::from(u32::MAX)
            {
                continue;
            }
            min_raw = new_min_raw;
            max_raw_end = new_max_raw_end;
            min_out = new_min_out;
            max_out_end = new_max_out_end;
            total_wgs = next_wgs;
            used[j] = true;
            group.push(j);
        }

        if group.len() == 1 {
            plans.push(PlannedDispatch::Single { index: i });
            continue;
        }

        let mut mip_a = [[0u32; 4]; MULTI_MAX_MIPS];
        let mut mip_b = [[0u32; 4]; MULTI_MAX_MIPS / 2];
        let mut end = 0u32;
        for (slot, &idx) in group.iter().enumerate() {
            let item = &items[idx];
            let p = item.params;
            let src_off = (item.raw_at - min_raw) as u32;
            let dst_off = (item.out_at - min_out) as u32;
            mip_a[slot] = [src_off, dst_off, p.width_height, p.row_pitch];
            let tb = (u32::from(p.tail_x()) & 0xFF)
                | ((u32::from(p.tail_y()) & 0xFF) << 8)
                | (u32::from(p.blocks_per_row()) << 16);
            end += item.workgroups_1d().expect("validated multi workgroups");
            let pair = slot / 2;
            let half = (slot % 2) * 2;
            mip_b[pair][half] = tb;
            mip_b[pair][half + 1] = end;
        }
        for slot in group.len()..MULTI_MAX_MIPS {
            let pair = slot / 2;
            let half = (slot % 2) * 2;
            mip_b[pair][half] = 0;
            mip_b[pair][half + 1] = end;
        }
        let params = MultiParams {
            packed_meta: key.packed_meta,
            xor_count: u32::from(key.xor_base) | ((group.len() as u32) << 16),
            xf89: key.xf89,
            yf89: key.yf89,
            xf01: key.xf01,
            xf23: key.xf23,
            xf45: key.xf45,
            xf67: key.xf67,
            yf01: key.yf01,
            yf23: key.yf23,
            yf45: key.yf45,
            yf67: key.yf67,
            mip_a,
            mip_b,
        };
        plans.push(PlannedDispatch::Multi {
            raw_base: min_raw,
            out_base: min_out,
            params,
            total_wgs: end,
            indices: group,
        });
    }
    plans
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BoundPass {
    None,
    Single4,
    Single8,
    Single16,
    Multi4,
    Multi8,
    Multi16,
}

impl BoundPass {
    #[inline]
    fn for_single_bpe(bpe: u32) -> Self {
        match bpe {
            16 => Self::Single16,
            8 => Self::Single8,
            _ => Self::Single4,
        }
    }

    #[inline]
    fn for_multi_bpe(bpe: u32) -> Self {
        match bpe {
            16 => Self::Multi16,
            8 => Self::Multi8,
            _ => Self::Multi4,
        }
    }

    #[inline]
    fn is_single(self) -> bool {
        matches!(self, Self::Single4 | Self::Single8 | Self::Single16)
    }

    #[inline]
    fn is_multi(self) -> bool {
        matches!(self, Self::Multi4 | Self::Multi8 | Self::Multi16)
    }
}

// SAFETY: caller supplies an open list created on the same device as `pass`.
unsafe fn bind_pass(
    list: &ID3D12GraphicsCommandList,
    pass: &Pass,
    bound: &mut BoundPass,
    want: BoundPass,
) {
    if *bound == want {
        return;
    }
    // SAFETY: list is open and `pass` belongs to the same D3D12 device.
    unsafe {
        match want {
            BoundPass::Single4 => {
                if !bound.is_single() {
                    list.SetComputeRootSignature(&pass.root);
                }
                list.SetPipelineState(&pass.pipeline);
            }
            BoundPass::Single8 => {
                if !bound.is_single() {
                    list.SetComputeRootSignature(&pass.root);
                }
                list.SetPipelineState(&pass.pipeline_bpe8);
            }
            BoundPass::Single16 => {
                if !bound.is_single() {
                    list.SetComputeRootSignature(&pass.root);
                }
                list.SetPipelineState(&pass.pipeline_bpe16);
            }
            BoundPass::Multi4 => {
                if !bound.is_multi() {
                    list.SetComputeRootSignature(&pass.multi_root);
                }
                list.SetPipelineState(&pass.multi_pipeline);
            }
            BoundPass::Multi8 => {
                if !bound.is_multi() {
                    list.SetComputeRootSignature(&pass.multi_root);
                }
                list.SetPipelineState(&pass.multi_pipeline_bpe8);
            }
            BoundPass::Multi16 => {
                if !bound.is_multi() {
                    list.SetComputeRootSignature(&pass.multi_root);
                }
                list.SetPipelineState(&pass.multi_pipeline_bpe16);
            }
            BoundPass::None => {}
        }
    }
    *bound = want;
}

/// Record a destination-compatible wave, returning every arena to COMMON.
///
/// # Safety
///
/// The caller provides an open graphics list, retains resources through
/// execution and records only the corresponding texture copies in `copy`.
pub(crate) unsafe fn record_wave<'a, O>(
    list: &ID3D12GraphicsCommandList,
    ops: &'a [O],
    detile: impl Fn(&'a O) -> Option<&'a Prepared>,
    copy: impl FnMut(&O),
) {
    // Every Prepared already initialized PASS. CPU-only waves must never
    // trigger shader compilation, even when GPU detiling is disabled.
    let pass = PASS.get().and_then(Option::as_ref);
    // SAFETY: forward the caller's open list, resource holds and copy contract.
    unsafe { record_wave_with(pass, list, ops, batch_enabled(), detile, copy) };
}

// SAFETY: same list and resource contract as record_wave. The test supplies
// its own device's pass instead of modifying the process-global one.
unsafe fn record_wave_with<'a, O>(
    pass: Option<&Pass>,
    list: &ID3D12GraphicsCommandList,
    ops: &'a [O],
    batch: bool,
    detile: impl Fn(&'a O) -> Option<&'a Prepared>,
    mut copy: impl FnMut(&O),
) {
    let mut bound = BoundPass::None;
    let mut pending: smallvec::SmallVec<[&'a Prepared; 16]> = smallvec::SmallVec::new();
    let flush_pending = |pending: &mut smallvec::SmallVec<[&'a Prepared; 16]>,
                         bound: &mut BoundPass| {
        if pending.is_empty() {
            return;
        }
        let pass = pass.expect("prepared detile pass");
        if pending.len() == 1 {
            let d = pending[0];
            // SAFETY: open list, matching device pass, and prepare validated resource bounds.
            unsafe {
                bind_pass(list, pass, bound, BoundPass::for_single_bpe(d.params.bpe()));
                dispatch_single(list, d);
            }
        } else {
            let inputs: smallvec::SmallVec<[BatchInput; 16]> =
                pending.iter().map(|d| BatchInput::from_prepared(d)).collect();
            let mut plans = plan_dispatches(&inputs);
            // Group plans by root signature and PSO (Single4..16, then Multi4..16) so
            // mixed waves switch SetComputeRootSignature at most once per batch.
            plans.sort_unstable_by_key(|plan| match plan {
                PlannedDispatch::Single { index } => BoundPass::for_single_bpe(pending[*index].params.bpe()) as u8,
                PlannedDispatch::Multi { indices, .. } => BoundPass::for_multi_bpe(pending[indices[0]].params.bpe()) as u8,
            });
            for plan in plans {
                match plan {
                    PlannedDispatch::Single { index } => {
                        let d = pending[index];
                        // SAFETY: open list, matching device pass, and validated single dispatch.
                        unsafe {
                            bind_pass(list, pass, bound, BoundPass::for_single_bpe(d.params.bpe()));
                            dispatch_single(list, d);
                        }
                    }
                    PlannedDispatch::Multi {
                        raw_base,
                        out_base,
                        params,
                        total_wgs,
                        indices,
                    } => {
                        let first = pending[indices[0]];
                        // SAFETY: every item in `indices` shares `first.raw` and
                        // `first.output` with disjoint UAV spans and checked offsets.
                        unsafe {
                            bind_pass(list, pass, bound, BoundPass::for_multi_bpe(first.params.bpe()));
                            dispatch_multi(
                                list,
                                &first.raw,
                                raw_base,
                                &first.output,
                                out_base,
                                &params,
                                total_wgs,
                            );
                        }
                    }
                }
            }
        }
        pending.clear();
    };

    schedule_wave(
        ops,
        batch,
        detile,
        |d| (d.output.as_raw() as usize, d.footprint.Offset, d.output_end),
        |command| match command {
            Command::Transition(arenas, before, after) => {
                flush_pending(&mut pending, &mut bound);
                let barriers: smallvec::SmallVec<[_; SCRATCH_ARENAS_MAX]> = arenas
                    .iter()
                    .map(|d| crate::host::transition(&d.output, before, after))
                    .collect();
                // SAFETY: the caller holds each arena through submission.
                unsafe { list.ResourceBarrier(&barriers) };
            }
            Command::BindPass => {
                // Bound lazily in `flush_pending` so a fully multi-batched wave
                // never binds the single-mip pipeline first.
            }
            Command::Dispatch(d) => {
                pending.push(d);
            }
            Command::Copy(op) => {
                flush_pending(&mut pending, &mut bound);
                copy(op);
            }
        },
    );
    flush_pending(&mut pending, &mut bound);
}

// SAFETY: caller supplies an open list, bound single pass, and live prepared resources.
unsafe fn dispatch_single(list: &ID3D12GraphicsCommandList, prepared: &Prepared) {
    let words = prepared.params.as_words();
    let (gx, gy) = prepared.params.workgroups_2d();
    // SAFETY: the list is open, the resources live through the submission, and
    // prepare established row, source, and output bounds.
    unsafe {
        list.SetComputeRoot32BitConstants(0, SINGLE_CONSTANTS, words.as_ptr().cast(), 0);
        list.SetComputeRootShaderResourceView(
            1,
            prepared.raw.GetGPUVirtualAddress() + prepared.raw_at,
        );
        list.SetComputeRootUnorderedAccessView(
            2,
            prepared.output.GetGPUVirtualAddress() + prepared.footprint.Offset,
        );
        list.Dispatch(gx, gy, 1);
    }
}

// SAFETY: caller supplies an open list, bound multi pass, and live shared raw/output buffers
// covering every mip offset encoded in `params`.
unsafe fn dispatch_multi(
    list: &ID3D12GraphicsCommandList,
    raw: &ID3D12Resource,
    raw_base: u64,
    output: &ID3D12Resource,
    out_base: u64,
    params: &MultiParams,
    total_wgs: u32,
) {
    let words = params.as_words();
    // SAFETY: the list is open, the buffers live through submission, and
    // `plan_dispatches` verified every mip's source and destination spans.
    unsafe {
        list.SetComputeRoot32BitConstants(0, MULTI_CONSTANTS, words.as_ptr().cast(), 0);
        list.SetComputeRootShaderResourceView(1, raw.GetGPUVirtualAddress() + raw_base);
        list.SetComputeRootUnorderedAccessView(2, output.GetGPUVirtualAddress() + out_base);
        list.Dispatch(total_wgs, 1, 1);
    }
}

/// Whether `layout` mip `mip` is eligible for GPU compute detiling under the
/// current runtime switches (`VICTORY_DETILE_GPU_XOR`) and console topology.
/// The caller retains the CPU detile path for every other layout.
pub(crate) fn supports(layout: &Layout, mip: u32) -> bool {
    supports_with_xor_and_pipes(
        layout,
        mip,
        xor_enabled(),
        Pipes::for_console(crate::console::current()),
    )
}

fn supports_with_xor_and_pipes(
    layout: &Layout,
    mip: u32,
    xor_and_tail: bool,
    pipes: Pipes,
) -> bool {
    let d = &layout.desc;
    let Some(m) = layout.mips.get(mip as usize) else {
        return false;
    };
    if d.dimension != Dimension::Tex2d
        || d.depth != 1
        || layout.thick
        || d.samples != 1
        || !matches!(d.block, 1 | 4)
        || !matches!(d.element_bytes, 4 | 8 | 16)
        || d.swizzle == Swizzle::LINEAR
    {
        return false;
    }
    let is_xor = d.swizzle.xor();
    let is_tail = m.tail.is_some();
    if (is_xor || is_tail) && !xor_and_tail {
        return false;
    }
    if !is_xor && !layout.addressable() {
        return false;
    }
    let element_log2 = d.element_bytes.trailing_zeros();
    if pattern_flips(d.swizzle, element_log2, pipes).is_none() {
        return false;
    }
    if let Some(tail) = m.tail {
        matches!(layout.alignment, 4096 | 65536)
            && tail.z == 0
            && tail.x.checked_add(m.width).is_some_and(|e| e <= layout.block[0])
            && tail.y.checked_add(m.height).is_some_and(|e| e <= layout.block[1])
    } else if is_xor {
        m.pitch % layout.block[0] == 0
    } else {
        m.pitch % layout.block[0] == 0
            && u64::from(m.width) * u64::from(m.height) * u64::from(d.element_bytes) >= 64 * 1024
            && u64::from(m.pitch) * u64::from(m.rows) * u64::from(d.element_bytes) >= 64 * 1024
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use victory_formats::texture::Desc;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Op {
        Gpu(usize, u64, u64),
        Upload,
        CardCopy,
    }

    #[derive(Debug, PartialEq)]
    enum Event {
        Barrier(Vec<usize>, D3D12_RESOURCE_STATES, D3D12_RESOURCE_STATES),
        BindPass,
        Dispatch(Op),
        Copy(Op),
    }

    fn trace(ops: &[Op], batch: bool) -> Vec<Event> {
        let mut events = Vec::new();
        let region = |op: &Op| match *op {
            Op::Gpu(arena, start, end) => (arena, start, end),
            _ => panic!("only GPU uploads can use scratch"),
        };
        schedule_wave(
            ops,
            batch,
            |op| matches!(op, Op::Gpu(..)).then_some(op),
            region,
            |cmd| {
                events.push(match cmd {
                    Command::Transition(arenas, before, after) => {
                        Event::Barrier(arenas.iter().map(|d| region(d).0).collect(), before, after)
                    }
                    Command::BindPass => Event::BindPass,
                    Command::Dispatch(d) => Event::Dispatch(*d),
                    Command::Copy(op) => Event::Copy(*op),
                })
            },
        );
        events
    }

    /// Exact software replica of HLSL `fold_axis_hi`.
    fn fold_axis_hi_cpu(c: u32, f23: u32, f45: u32, f67: u32, f89: u32) -> u32 {
        let mut acc = 0u32;
        if c & 4 != 0 { acc ^= f23 & 0xFFFF; }
        if c & 8 != 0 { acc ^= f23 >> 16; }
        if c & 16 != 0 { acc ^= f45 & 0xFFFF; }
        if c & 32 != 0 { acc ^= f45 >> 16; }
        if c & 64 != 0 { acc ^= f67 & 0xFFFF; }
        if c & 128 != 0 { acc ^= f67 >> 16; }
        if c & 256 != 0 { acc ^= f89 & 0xFFFF; }
        if c & 512 != 0 { acc ^= f89 >> 16; }
        acc
    }

    /// Exact software replica of HLSL `fold_axis_full`.
    fn fold_axis_full_cpu(c: u32, f01: u32, f23: u32, f45: u32, f67: u32, f89: u32) -> u32 {
        let mut acc = fold_axis_hi_cpu(c, f23, f45, f67, f89);
        if c & 1 != 0 { acc ^= f01 & 0xFFFF; }
        if c & 2 != 0 { acc ^= f01 >> 16; }
        acc
    }

    /// Exact software replica of the HLSL address calculation for one coordinate.
    fn eval_single_addr(p: &SingleParams, x: u32, y: u32) -> u32 {
        let bw_log2 = (p.packed_meta >> 8) & 0xFF;
        let bh_log2 = (p.packed_meta >> 16) & 0xFF;
        let block_log2 = p.packed_meta >> 24;
        let blocks_per_row = u32::from(p.blocks_per_row());
        let xor_base = u32::from(p.xor_base());
        let tx = x + u32::from(p.tail_x());
        let ty = y + u32::from(p.tail_y());
        let block_idx = (ty >> bh_log2) * blocks_per_row + (tx >> bw_log2);
        let y_xor = xor_base ^ fold_axis_full_cpu(ty, p.yf01, p.yf23, p.yf45, p.yf67, p.yf89);
        let x_xor = fold_axis_full_cpu(tx, p.xf01, p.xf23, p.xf45, p.xf67, p.xf89);
        (block_idx << block_log2) + (y_xor ^ x_xor)
    }

    /// Exact software replica of HLSL `detile_strip` (including the 4-element fast
    /// XOR-step path, coalesced 4B/8B/16B Load4/Store4 paths, and partial tails).
    fn simulate_strip(
        tiled: &[u8],
        out: &mut [u8],
        x: u32,
        y: u32,
        width: u32,
        row_pitch: u32,
        src_base: u32,
        dst_base: u32,
        packed_meta: u32,
        blocks_per_row: u32,
        xor_base: u32,
        tail_x: u32,
        tail_y: u32,
        xf: [u32; 5],
        yf: [u32; 5],
    ) {
        let bpe = packed_meta & 0xFF;
        let bw_log2 = (packed_meta >> 8) & 0xFF;
        let bh_log2 = (packed_meta >> 16) & 0xFF;
        let block_log2 = packed_meta >> 24;
        let tx = x + tail_x;
        let ty = y + tail_y;
        let y_xor = xor_base ^ fold_axis_full_cpu(ty, yf[0], yf[1], yf[2], yf[3], yf[4]);
        let row_blocks = (ty >> bh_log2) * blocks_per_row;
        let x0 = xf[0] & 0xFFFF;
        let x1 = xf[0] >> 16;

        let (s0, s1, s2, s3) = if (tail_x & 3) == 0 && bw_log2 >= 2 {
            let block_base = src_base + ((row_blocks + (tx >> bw_log2)) << block_log2);
            let off0 = y_xor ^ fold_axis_hi_cpu(tx, xf[1], xf[2], xf[3], xf[4]);
            (
                block_base + off0,
                block_base + (off0 ^ x0),
                block_base + (off0 ^ x1),
                block_base + (off0 ^ x0 ^ x1),
            )
        } else {
            let addr = |cx: u32| {
                src_base
                    + ((row_blocks + (cx >> bw_log2)) << block_log2)
                    + (y_xor ^ fold_axis_full_cpu(cx, xf[0], xf[1], xf[2], xf[3], xf[4]))
            };
            (addr(tx), addr(tx + 1), addr(tx + 2), addr(tx + 3))
        };

        let dst = (dst_base + y * row_pitch + x * bpe) as usize;
        let (s0, s1, s2, s3) = (s0 as usize, s1 as usize, s2 as usize, s3 as usize);
        if x + 3 < width {
            if bpe == 16 {
                out[dst..dst + 16].copy_from_slice(&tiled[s0..s0 + 16]);
                out[dst + 16..dst + 32].copy_from_slice(&tiled[s1..s1 + 16]);
                out[dst + 32..dst + 48].copy_from_slice(&tiled[s2..s2 + 16]);
                out[dst + 48..dst + 64].copy_from_slice(&tiled[s3..s3 + 16]);
            } else if bpe == 8 {
                if s1 == s0 + 8 {
                    out[dst..dst + 16].copy_from_slice(&tiled[s0..s0 + 16]);
                } else {
                    out[dst..dst + 8].copy_from_slice(&tiled[s0..s0 + 8]);
                    out[dst + 8..dst + 16].copy_from_slice(&tiled[s1..s1 + 8]);
                }
                if s3 == s2 + 8 {
                    out[dst + 16..dst + 32].copy_from_slice(&tiled[s2..s2 + 16]);
                } else {
                    out[dst + 16..dst + 24].copy_from_slice(&tiled[s2..s2 + 8]);
                    out[dst + 24..dst + 32].copy_from_slice(&tiled[s3..s3 + 8]);
                }
            } else if s1 == s0 + 4 && s2 == s0 + 8 && s3 == s0 + 12 {
                out[dst..dst + 16].copy_from_slice(&tiled[s0..s0 + 16]);
            } else {
                out[dst..dst + 4].copy_from_slice(&tiled[s0..s0 + 4]);
                out[dst + 4..dst + 8].copy_from_slice(&tiled[s1..s1 + 4]);
                out[dst + 8..dst + 12].copy_from_slice(&tiled[s2..s2 + 4]);
                out[dst + 12..dst + 16].copy_from_slice(&tiled[s3..s3 + 4]);
            }
        } else {
            let n = bpe as usize;
            out[dst..dst + n].copy_from_slice(&tiled[s0..s0 + n]);
            if x + 1 < width {
                out[dst + n..dst + 2 * n].copy_from_slice(&tiled[s1..s1 + n]);
            }
            if x + 2 < width {
                out[dst + 2 * n..dst + 3 * n].copy_from_slice(&tiled[s2..s2 + n]);
            }
        }
    }

    fn simulate_single_shader(p: &SingleParams, tiled: &[u8], out: &mut [u8]) {
        let (gx, gy) = p.workgroups_2d();
        let width = p.width();
        let height = p.height();
        let xf = [p.xf01, p.xf23, p.xf45, p.xf67, p.xf89];
        let yf = [p.yf01, p.yf23, p.yf45, p.yf67, p.yf89];
        for wy in 0..gy {
            for wx in 0..gx {
                for ly in 0..8 {
                    for lx in 0..8 {
                        let x = (wx * 8 + lx) * 4;
                        let y = wy * 8 + ly;
                        if x >= width || y >= height {
                            continue;
                        }
                        simulate_strip(
                            tiled,
                            out,
                            x,
                            y,
                            width,
                            p.row_pitch,
                            0,
                            0,
                            p.packed_meta,
                            u32::from(p.blocks_per_row()),
                            u32::from(p.xor_base()),
                            u32::from(p.tail_x()),
                            u32::from(p.tail_y()),
                            xf,
                            yf,
                        );
                    }
                }
            }
        }
    }

    fn simulate_multi_shader(p: &MultiParams, total_wgs: u32, tiled: &[u8], out: &mut [u8]) {
        let xf = [p.xf01, p.xf23, p.xf45, p.xf67, p.xf89];
        let yf = [p.yf01, p.yf23, p.yf45, p.yf67, p.yf89];
        let xor_base = p.xor_count & 0xFFFF;
        for wg in 0..total_wgs {
            if wg >= p.mip_b[2][3] {
                continue;
            }
            let mut first = 0u32;
            let mut ma = p.mip_a[0];
            let mut tb = p.mip_b[0][0];
            let e0 = p.mip_b[0][1];
            if wg >= e0 { first = e0; ma = p.mip_a[1]; tb = p.mip_b[0][2]; }
            let e1 = p.mip_b[0][3];
            if wg >= e1 { first = e1; ma = p.mip_a[2]; tb = p.mip_b[1][0]; }
            let e2 = p.mip_b[1][1];
            if wg >= e2 { first = e2; ma = p.mip_a[3]; tb = p.mip_b[1][2]; }
            let e3 = p.mip_b[1][3];
            if wg >= e3 { first = e3; ma = p.mip_a[4]; tb = p.mip_b[2][0]; }
            let e4 = p.mip_b[2][1];
            if wg >= e4 { first = e4; ma = p.mip_a[5]; tb = p.mip_b[2][2]; }

            let width = ma[2] & 0xFFFF;
            let height = ma[2] >> 16;
            let cols = (width + 31) >> 5;
            let local_wg = wg - first;
            let gy = local_wg / cols;
            let gx = local_wg - gy * cols;
            let tail_x = tb & 0xFF;
            let tail_y = (tb >> 8) & 0xFF;
            let blocks_per_row = tb >> 16;
            for ly in 0..8 {
                for lx in 0..8 {
                    let x = (gx * 8 + lx) * 4;
                    let y = gy * 8 + ly;
                    if x >= width || y >= height {
                        continue;
                    }
                    simulate_strip(
                        tiled,
                        out,
                        x,
                        y,
                        width,
                        ma[3],
                        ma[0],
                        ma[1],
                        p.packed_meta,
                        blocks_per_row,
                        xor_base,
                        tail_x,
                        tail_y,
                        xf,
                        yf,
                    );
                }
            }
        }
    }

    #[test]
    fn shaders_compile_with_fxc() {
        let single = crate::host::compile(SHADER, s!("main"), s!("cs_5_1"))
            .expect("single-mip detile cs_5_1 shader must compile");
        let multi = crate::host::compile(MULTI_SHADER, s!("main"), s!("cs_5_1"))
            .expect("multi-mip detile cs_5_1 shader must compile");
        assert!(single.len() > 64, "single DXBC unexpectedly small");
        assert!(multi.len() > 64, "multi DXBC unexpectedly small");
        assert_ne!(single, multi);
    }

    #[test]
    fn detile_batch_defaults_on_and_accepts_kill_switches() {
        assert!(batch_setting(None));
        assert!(batch_setting(Some("1")));
        for off in ["0", " off ", "FALSE", "No"] {
            assert!(!batch_setting(Some(off)));
        }
        let ops = [Op::Gpu(1, 0, 512), Op::Gpu(1, 512, 1024)];
        assert_eq!(trace(&ops, batch_setting(Some("0"))), trace(&ops, false));
    }

    #[test]
    fn detile_wave_batches_each_arena_once_and_preserves_mixed_writes() {
        use Event::*;
        use Op::*;
        // All copies can target the same subresource. Arena 7 reservations
        // arrive out of order, adjacent, and interleaved with another arena.
        let a = Gpu(7, 512, 1024);
        let b = Gpu(3, 0, 512);
        let c = Gpu(7, 0, 512);
        let ops = [Upload, a, CardCopy, b, Upload, c];
        let common = D3D12_RESOURCE_STATE_COMMON;
        let uav = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        let source = D3D12_RESOURCE_STATE_COPY_SOURCE;
        assert_eq!(
            trace(&ops, true),
            [
                Barrier(vec![7, 3], common, uav),
                BindPass,
                Dispatch(a),
                Dispatch(b),
                Dispatch(c),
                Barrier(vec![7, 3], uav, source),
                Copy(Upload),
                Copy(a),
                Copy(CardCopy),
                Copy(b),
                Copy(Upload),
                Copy(c),
                Barrier(vec![7, 3], source, common),
            ]
        );
    }

    #[test]
    fn detile_wave_reduces_many_uploads_to_three_transitions() {
        let ops: Vec<_> = (0..32)
            .map(|i| Op::Gpu(1, i * 512, (i + 1) * 512))
            .collect();
        for (batch, expected) in [(false, 3 * ops.len()), (true, 3)] {
            let events = trace(&ops, batch);
            let count: usize = events
                .iter()
                .map(|e| match e {
                    Event::Barrier(arenas, ..) => arenas.len(),
                    _ => 0,
                })
                .sum();
            assert_eq!(count, expected);
            assert_eq!(
                events.iter().filter(|e| matches!(e, Event::BindPass)).count(),
                1
            );
            assert_eq!(events[1], Event::BindPass);
            assert_eq!(events.len(), expected + 2 * ops.len() + 1);
        }
    }

    #[test]
    fn detile_wave_serializes_aliases_and_skips_non_gpu_waves() {
        use Op::*;
        let a = Gpu(1, 512, 2048);
        for alias in [a, Gpu(1, 0, 1024), Gpu(1, 1024, 1536)] {
            let ops = [a, Upload, Gpu(2, 0, 512), alias];
            assert_eq!(trace(&ops, true), trace(&ops, false));
        }
        assert_eq!(
            trace(&[Upload, CardCopy], true),
            [Event::Copy(Upload), Event::Copy(CardCopy)]
        );
        assert!(trace(&[], true).is_empty());
    }

    #[test]
    fn scratch_pool_bounds_bursts_and_reuses_only_retired_space() {
        let pool = Mutex::new(ScratchPool::new());
        let make = |size| pool.try_lock().ok().map(|_| size);
        let reserve = |size| output_buffer_in(&pool, size, 1, 2, make);
        let first = reserve(1).unwrap();
        let rest = reserve(SCRATCH_BYTES - 512).unwrap();
        assert_eq!(rest.1, 512);
        assert!(Arc::ptr_eq(&first.2, &rest.2));
        let second = reserve(SCRATCH_BYTES).unwrap();
        assert!(!Arc::ptr_eq(&first.2, &second.2));
        drop(first);
        assert!(reserve(512).is_none());
        drop(rest);
        let reused = output_buffer_in(&pool, 512, 1, 2, |_| panic!("should reuse")).unwrap();
        assert_eq!(reused.1, 0);
        assert!(!Arc::ptr_eq(&second.2, &reused.2));
        assert!(reserve(SCRATCH_BYTES + 1).is_none());
        assert!(reserve(u64::MAX).is_none());
    }

    #[test]
    fn scratch_pool_avoids_repinning_nearly_full_older_frame_arenas() {
        let pool = Mutex::new(ScratchPool::new());
        let make = |size| Some(size);
        // Frame 1 fills arena 0 past half capacity (12 MiB of 16 MiB).
        let frame1 = output_buffer_in(&pool, 12 << 20, 1, 2, make).unwrap();
        assert_eq!(frame1.1, 0);
        // Frame 2 arrives while frame 1 is still in flight: small mip must NOT
        // re-pin arena 0, so arena 0 can retire cleanly after frame 1 finishes.
        let frame2 = output_buffer_in(&pool, 256 << 10, 2, 2, make).unwrap();
        assert!(!Arc::ptr_eq(&frame1.2, &frame2.2));
        assert_eq!(frame2.1, 0);
        // Same-frame mips pack into frame 2's arena.
        let frame2_b =
            output_buffer_in(&pool, 256 << 10, 2, 2, |_| panic!("pack same frame")).unwrap();
        assert!(Arc::ptr_eq(&frame2.2, &frame2_b.2));
        assert_eq!(frame2_b.1, 256 << 10);
        // Frame 3 arrives with both arenas in flight at limit=2: arena 0 is >=50%
        // full so it is NOT re-pinned; arena 1 is <50% full so frame 3 may share it.
        let frame3 = output_buffer_in(&pool, 512 << 10, 3, 2, |_| panic!("at limit")).unwrap();
        assert!(Arc::ptr_eq(&frame2.2, &frame3.2));
        // Once frame 1 retires, arena 0 resets cleanly to offset 0.
        drop(frame1);
        let reused = output_buffer_in(&pool, 1 << 20, 4, 2, |_| panic!("reuse idle")).unwrap();
        assert_eq!(reused.1, 0);
        assert!(!Arc::ptr_eq(&frame2.2, &reused.2));
    }

    #[test]
    fn scratch_pool_trims_idle_arenas_and_respects_vram_pressure() {
        use crate::cardmem::Figures;
        let f = Figures {
            budget: 7 << 30,
            system: 8 << 30,
            used: 4 << 30,
        };
        let threshold = crate::cardmem::compaction_threshold_for(f, true);
        assert_eq!(arena_limit_for(false, Some((f, threshold))), SCRATCH_ARENAS_MAX);
        assert_eq!(arena_limit_for(true, Some((f, threshold))), SCRATCH_ARENAS_TIGHT);
        let invalid = Figures {
            budget: 0,
            system: 0,
            ..f
        };
        assert_eq!(arena_limit_for(true, Some((invalid, 0))), SCRATCH_ARENAS_TIGHT);
        assert_eq!(arena_limit_for(false, Some((invalid, 0))), SCRATCH_ARENAS_MAX);
        assert_eq!(
            arena_limit_for(true, Some((Figures { used: threshold + 1, ..f }, threshold))),
            2
        );
        assert_eq!(
            arena_limit_for(true, Some((Figures { used: f.target() + 1, ..f }, threshold))),
            1
        );
        assert_eq!(
            arena_limit_for(false, Some((Figures { used: f.target() + 1, ..f }, threshold))),
            2
        );
        assert_eq!(
            arena_limit_for(false, Some((Figures { used: f.budget + 1, ..f }, threshold))),
            1
        );

        let pool = Mutex::new(ScratchPool::new());
        let a = output_buffer_in(&pool, SCRATCH_BYTES, 1, 3, Some).unwrap();
        let b = output_buffer_in(&pool, SCRATCH_BYTES, 1, 3, Some).unwrap();
        let c = output_buffer_in(&pool, SCRATCH_BYTES, 1, 3, Some).unwrap();
        drop((a, b, c));
        // First tick stamps idle_since; excess above limit=3 is 0 so none dropped yet.
        assert!(trim_idle_in(&pool, 1_000, 3, 1, SCRATCH_IDLE_MS).is_empty());
        assert_eq!(pool.lock().unwrap().arenas.len(), 3);
        // After SCRATCH_IDLE_MS, keep only 1 warm idle arena.
        let dropped = trim_idle_in(&pool, 1_000 + SCRATCH_IDLE_MS, 3, 1, SCRATCH_IDLE_MS);
        assert_eq!(dropped.len(), 2);
        assert_eq!(pool.lock().unwrap().arenas.len(), 1);
        // Over-budget (keep=0) drops even the warm arena immediately.
        let dropped = trim_idle_in(&pool, 2_000 + SCRATCH_IDLE_MS, 1, 0, SCRATCH_IDLE_MS);
        assert_eq!(dropped.len(), 1);
        assert!(pool.lock().unwrap().arenas.is_empty());
    }

    #[test]
    fn scratch_allocation_is_unlocked_and_failure_allows_retry() {
        let pool = Mutex::new(ScratchPool::<u64>::new());
        assert!(output_buffer_in(&pool, 512, 1, 2, |_| {
            assert!(
                output_buffer_in(&pool, 512, 1, 2, |_| panic!("concurrent allocation")).is_none()
            );
            None
        })
        .is_none());
        assert!(output_buffer_in(&pool, 512, 1, 2, Some).is_some());
    }

    fn layout_desc(
        swizzle: Swizzle,
        dimension: Dimension,
        width: u32,
        height: u32,
        depth: u32,
        element_bytes: u32,
        block: u32,
        mips: u32,
    ) -> Layout {
        Layout::new(&Desc {
            dimension,
            width,
            height,
            depth,
            mips,
            element_bytes,
            block,
            samples: 1,
            swizzle,
        })
        .expect("valid test layout")
    }

    fn layout_with(
        swizzle: Swizzle,
        dimension: Dimension,
        width: u32,
        height: u32,
        depth: u32,
        element_bytes: u32,
        mips: u32,
    ) -> Layout {
        layout_desc(swizzle, dimension, width, height, depth, element_bytes, 4, mips)
    }

    #[test]
    fn supports_modes_tails_and_xor_toggle() {
        use Dimension::{Tex1d, Tex2d, Tex3d};
        for pipes in [Pipes::SeriesX, Pipes::SeriesS] {
            // Non-XOR >= 64 KiB mips work regardless of VICTORY_DETILE_GPU_XOR.
            let bc7 = layout_desc(Swizzle::SW_64KB_S, Tex2d, 512, 512, 1, 16, 4, 8);
            assert!(supports_with_xor_and_pipes(&bc7, 0, false, pipes));
            assert!(supports_with_xor_and_pipes(&bc7, 0, true, pipes));
            // Uncompressed R8G8B8A8 (4B) and R16G16B16A16 (8B) are also supported.
            let rgba8 = layout_desc(Swizzle::SW_64KB_D, Tex2d, 256, 256, 1, 4, 1, 8);
            assert!(supports_with_xor_and_pipes(&rgba8, 0, false, pipes));
            assert!(supports_with_xor_and_pipes(&rgba8, 0, true, pipes));
            let rgba16 = layout_desc(Swizzle::SW_64KB_S, Tex2d, 256, 256, 1, 8, 1, 8);
            assert!(supports_with_xor_and_pipes(&rgba16, 0, false, pipes));
            assert!(supports_with_xor_and_pipes(&rgba16, 0, true, pipes));

            // Packed mip-tail levels are gated by VICTORY_DETILE_GPU_XOR.
            assert!(bc7.first_tail_mip < bc7.desc.mips);
            for mip in bc7.first_tail_mip..bc7.desc.mips {
                assert!(bc7.mips[mip as usize].tail.is_some());
                assert!(!supports_with_xor_and_pipes(&bc7, mip, false, pipes));
                assert!(supports_with_xor_and_pipes(&bc7, mip, true, pipes));
            }
            for mip in rgba8.first_tail_mip..rgba8.desc.mips {
                assert!(!supports_with_xor_and_pipes(&rgba8, mip, false, pipes));
                assert!(supports_with_xor_and_pipes(&rgba8, mip, true, pipes));
            }

            // Full GFX10 XOR swizzle modes are gated by VICTORY_DETILE_GPU_XOR.
            for xor_swizzle in [
                Swizzle::SW_64KB_S_X,
                Swizzle::SW_64KB_D_X,
                Swizzle::SW_64KB_R_X,
                Swizzle::SW_64KB_Z_X,
                Swizzle::SW_64KB_S_T,
                Swizzle::SW_64KB_D_T,
                Swizzle::SW_4KB_S_X,
                Swizzle::SW_4KB_D_X,
            ] {
                let l = layout_desc(xor_swizzle, Tex2d, 512, 512, 1, 16, 4, 8);
                assert!(!supports_with_xor_and_pipes(&l, 0, false, pipes), "{xor_swizzle:?}");
                assert!(supports_with_xor_and_pipes(&l, 0, true, pipes), "{xor_swizzle:?}");
                for mip in l.first_tail_mip..l.desc.mips {
                    assert!(!supports_with_xor_and_pipes(&l, mip, false, pipes));
                    assert!(supports_with_xor_and_pipes(&l, mip, true, pipes));
                }
            }

            // Unsupported modes always decline even when XOR/tail support is on.
            for (l, mip) in [
                (layout_desc(Swizzle::LINEAR, Tex2d, 512, 512, 1, 16, 4, 1), 0),
                (layout_desc(Swizzle::SW_4KB_R_X, Tex2d, 512, 512, 1, 16, 4, 1), 0),
                (layout_desc(Swizzle::SW_64KB_S, Tex3d, 512, 512, 8, 16, 4, 1), 0),
                (layout_desc(Swizzle::SW_64KB_S, Tex1d, 512, 1, 1, 4, 1, 1), 0),
                (layout_desc(Swizzle::SW_64KB_S, Tex2d, 512, 512, 2, 16, 4, 1), 0),
                (layout_desc(Swizzle::SW_64KB_S, Tex2d, 64, 64, 1, 16, 4, 1), 0),
                (layout_desc(Swizzle::SW_64KB_S, Tex2d, 512, 512, 1, 1, 1, 1), 0),
                (layout_desc(Swizzle::SW_64KB_S, Tex2d, 512, 512, 1, 2, 1, 1), 0),
                (layout_desc(Swizzle::SW_64KB_S, Tex2d, 512, 512, 1, 16, 4, 1), 1),
            ] {
                assert!(!supports_with_xor_and_pipes(&l, mip, true, pipes), "{:?} mip {mip}", l.desc);
            }
        }
    }

    #[test]
    fn prepare_falls_back_without_touching_a_device_for_ineligible_mips() {
        let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        // LINEAR, 3D, multi-slice, 1B/2B, SW_4KB_R_X, and out-of-range mips
        // must decline before touching the D3D12 pass, scratch pool, or upload ring.
        let ineligible = [
            (layout_desc(Swizzle::LINEAR, Dimension::Tex2d, 512, 512, 1, 16, 4, 1), 0),
            (layout_desc(Swizzle::SW_4KB_R_X, Dimension::Tex2d, 512, 512, 1, 16, 4, 1), 0),
            (layout_desc(Swizzle::SW_64KB_S, Dimension::Tex3d, 512, 512, 4, 16, 4, 1), 0),
            (layout_desc(Swizzle::SW_64KB_S, Dimension::Tex2d, 512, 512, 2, 16, 4, 1), 0),
            (layout_desc(Swizzle::SW_64KB_S, Dimension::Tex2d, 512, 512, 1, 1, 1, 1), 0),
            (layout_desc(Swizzle::SW_64KB_S, Dimension::Tex2d, 512, 512, 1, 16, 4, 1), 9),
        ];
        let small_src = vec![0u8; 1024];
        for (l, mip) in ineligible {
            assert!(prepare(&l, mip, &small_src, footprint, 1024).is_none());
        }
        // Undersized source buffer for an otherwise-eligible XOR layout also
        // declines immediately before touching any D3D12 device.
        let xor_layout = layout_desc(Swizzle::SW_64KB_S_X, Dimension::Tex2d, 512, 512, 1, 16, 4, 1);
        assert!(prepare(&xor_layout, 0, &small_src, footprint, 256 * 1024).is_none());
    }

    #[test]
    fn shader_addresses_and_strip_detile_match_victory_formats_across_formats_and_mip_tails() {
        // Format matrix covering BC1/BC4 (8B, 4x4), BC3/BC5/BC7 (16B, 4x4),
        // R8G8B8A8 (4B, 1x1), R16G16B16A16 (8B, 1x1), and R32G32B32A32 (16B, 1x1).
        let formats: &[(&str, u32, u32, u32, u32, u32)] = &[
            ("BC1/BC4", 8, 4, 517, 269, 8),
            ("BC3/BC5/BC7", 16, 4, 517, 269, 8),
            ("R8G8B8A8", 4, 1, 259, 133, 8),
            ("R16G16B16A16", 8, 1, 197, 131, 8),
            ("R32G32B32A32", 16, 1, 131, 99, 7),
        ];
        for swizzle in [
            Swizzle::SW_256B_S,
            Swizzle::SW_256B_D,
            Swizzle::SW_4KB_S,
            Swizzle::SW_4KB_D,
            Swizzle::SW_64KB_S,
            Swizzle::SW_64KB_D,
        ] {
            for &(name, bpe, block, w, h, mips) in formats {
                let l = layout_desc(swizzle, Dimension::Tex2d, w, h, 1, bpe, block, mips);
                let mut tiled = vec![0u8; l.size as usize];
                for (i, byte) in tiled.iter_mut().enumerate() {
                    *byte = (i.wrapping_mul(131) ^ (i >> 7) ^ 0x5A) as u8;
                }
                for mip in 0..l.desc.mips {
                    if !supports_with_xor_and_pipes(&l, mip, true, Pipes::SeriesX) {
                        continue;
                    }
                    let m = &l.mips[mip as usize];
                    let row_bytes = m.width as usize * bpe as usize;
                    let row_pitch = row_bytes.next_multiple_of(256);
                    let p = parameters_for(
                        &l,
                        mip,
                        row_pitch as u32,
                        0,
                        Pipes::SeriesX,
                        0,
                        true,
                    )
                    .expect("shader parameters");
                    // 1. Address parity against `victory_formats::Layout::offset` at every element.
                    for y in 0..m.height {
                        for x in 0..m.width {
                            let expected = l.offset(mip, x, y, 0).unwrap() - m.offset;
                            let got = u64::from(eval_single_addr(&p, x, y));
                            assert_eq!(
                                got, expected,
                                "{name} {swizzle:?} mip {mip} tail={:?} ({x},{y})",
                                m.tail
                            );
                        }
                    }
                    // 2. Byte-exact 4-texel strip detile parity against `victory_formats::Layout::detile`.
                    let src_start = m.offset as usize;
                    let src_len = required_source_bytes(&l, mip).unwrap() as usize;
                    let src_slice = &tiled[src_start..src_start + src_len];
                    let out_len = (m.height as usize - 1) * row_pitch + row_bytes;
                    let mut gpu_out = vec![0xCCu8; out_len];
                    simulate_single_shader(&p, src_slice, &mut gpu_out);
                    let mut cpu_out = vec![0xCCu8; out_len];
                    l.detile(&tiled, mip, 0, &mut cpu_out, row_pitch, 0)
                        .expect("CPU detile");
                    assert_eq!(
                        gpu_out, cpu_out,
                        "byte mismatch for {name} {swizzle:?} mip {mip} tail={:?}",
                        m.tail
                    );
                }
            }
        }
    }

    #[test]
    fn xor_swizzle_modes_match_gfx10_addrlib_and_biject_with_tails_and_pipe_bank_xor() {
        // 1. Hand-checked AMD addrlib golden offsets for SW_64KB_R_X, 32 pipes / 8 packers
        //    (Series X), 4-byte R8G8B8A8, 512x256 (blocks are 128x128).
        let rx = layout_desc(Swizzle::SW_64KB_R_X, Dimension::Tex2d, 512, 256, 1, 4, 1, 1);
        assert_eq!(rx.block, [128, 128, 1]);
        let p0 = parameters_for(&rx, 0, 2048, 0, Pipes::SeriesX, 0, true).unwrap();
        assert_eq!(eval_single_addr(&p0, 1, 0), 1 << 2);
        assert_eq!(eval_single_addr(&p0, 0, 16), (1 << 8) | (1 << 9));
        // x=128 steps to the next 64 KiB block and XORs bits 8 and 15 inside it.
        assert_eq!(eval_single_addr(&p0, 128, 0), 65536 | (1 << 8) | (1 << 15));
        // y=128 steps 4 blocks down and XORs bit 8 inside the block.
        assert_eq!(eval_single_addr(&p0, 0, 128), (4 * 65536) | (1 << 8));
        // Array slice z=1 flips bit 11 (z0).
        let p_z1 = parameters_for(&rx, 0, 2048, 1, Pipes::SeriesX, 0, true).unwrap();
        assert_eq!(eval_single_addr(&p_z1, 0, 0), 1 << 11);
        // Base swizzle pipe_bank_xor=1 flips bit 8 of every element.
        let p_xor1 = parameters_for(&rx, 0, 2048, 0, Pipes::SeriesX, 1, true).unwrap();
        assert_eq!(eval_single_addr(&p_xor1, 0, 16), 1 << 9);
        // 64 KiB blocks on Series X (32 pipes) have 1 bank bit at bit 7 -> address bit 15;
        // bits above bit 7 are masked out.
        let p_bank = parameters_for(&rx, 0, 2048, 0, Pipes::SeriesX, 0x180, true).unwrap();
        assert_eq!(eval_single_addr(&p_bank, 0, 0), 1 << 15);
        assert_eq!(block_xor(Swizzle::SW_64KB_R_X, 16, Pipes::SeriesX, 0xFFFF), 0x9F00);
        assert_eq!(block_xor(Swizzle::SW_64KB_R_X, 16, Pipes::SeriesS, 0xFFFF), 0xE700);
        assert_eq!(block_xor(Swizzle::SW_4KB_S_X, 12, Pipes::SeriesX, 0xFFFF), 0x0F00);
        assert_eq!(block_xor(Swizzle::SW_4KB_S_X, 12, Pipes::SeriesS, 0xFFFF), 0x0700);

        // 2. Full bijection + 4-texel strip fast-path verification across all XOR modes,
        //    Series X & Series S, multiple pipe_bank_xor values, all 4B/8B/16B formats,
        //    and all mips including packed mip-tails.
        let xor_modes = [
            Swizzle::SW_64KB_S_X,
            Swizzle::SW_64KB_D_X,
            Swizzle::SW_64KB_R_X,
            Swizzle::SW_64KB_Z_X,
            Swizzle::SW_64KB_S_T,
            Swizzle::SW_64KB_D_T,
            Swizzle::SW_4KB_S_X,
            Swizzle::SW_4KB_D_X,
        ];
        let format_cases: &[(u32, u32, u32, u32, u32)] = &[
            (4, 1, 133, 71, 7),  // R8G8B8A8
            (8, 1, 69, 67, 7),   // R16G16B16A16
            (8, 4, 260, 140, 7), // BC1 / BC4
            (16, 4, 260, 140, 7), // BC3 / BC5 / BC7
        ];
        for swizzle in xor_modes {
            for (pipes, pbx) in [
                (Pipes::SeriesX, 0u32),
                (Pipes::SeriesX, 0x1F3u32),
                (Pipes::SeriesS, 0x2Du32),
            ] {
                for &(bpe, block, w, h, mips) in format_cases {
                    let l = layout_desc(swizzle, Dimension::Tex2d, w, h, 1, bpe, block, mips);
                    let mut seen = vec![false; l.size as usize];
                    let mut tiled = vec![0u8; l.size as usize];
                    for (i, b) in tiled.iter_mut().enumerate() {
                        *b = (i.wrapping_mul(73) ^ (i >> 5) ^ 0xA5) as u8;
                    }
                    for mip in 0..l.desc.mips {
                        let m = &l.mips[mip as usize];
                        let row_bytes = m.width as usize * bpe as usize;
                        let row_pitch = row_bytes.next_multiple_of(256);
                        let p = parameters_for(&l, mip, row_pitch as u32, 0, pipes, pbx, true)
                            .expect("XOR params");
                        let out_len = (m.height as usize - 1) * row_pitch + row_bytes;
                        let src_start = m.offset as usize;
                        let src_len = required_source_bytes(&l, mip).unwrap() as usize;
                        let src_slice = &tiled[src_start..src_start + src_len];
                        let mut gpu_out = vec![0xEEu8; out_len];
                        simulate_single_shader(&p, src_slice, &mut gpu_out);

                        for y in 0..m.height {
                            for x in 0..m.width {
                                let rel = eval_single_addr(&p, x, y) as usize;
                                assert!(
                                    rel + bpe as usize <= src_len,
                                    "{swizzle:?} {pipes:?} mip {mip} ({x},{y}) rel={rel} >= {src_len}"
                                );
                                assert_eq!(rel % bpe as usize, 0);
                                let abs = src_start + rel;
                                assert!(
                                    !seen[abs],
                                    "collision in {swizzle:?} {pipes:?} pbx={pbx:#x} mip {mip} ({x},{y}) at {abs:#x}"
                                );
                                seen[abs] = true;
                                let dst = y as usize * row_pitch + x as usize * bpe as usize;
                                assert_eq!(
                                    &gpu_out[dst..dst + bpe as usize],
                                    &tiled[abs..abs + bpe as usize],
                                    "strip mismatch for {swizzle:?} {pipes:?} mip {mip} ({x},{y})"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn multi_mip_batch_packing_and_shader_simulation() {
        // 1. Build an 8-mip BC7 SW_64KB_S texture (mix of non-tail mips + 64 KiB mip-tail mips),
        //    pack every mip into shared upload and scratch buffers, verify `plan_dispatches`
        //    coalesces up to 6 mips per dispatch (8 mips -> 6 + 2), and simulate `MULTI_SHADER`
        //    byte-for-byte against `victory_formats::Layout::detile`.
        for &(name, swizzle, bpe, block, w, h, mips) in &[
            ("BC7 64K_S", Swizzle::SW_64KB_S, 16u32, 4u32, 1024u32, 512u32, 8u32),
            ("BC1 64K_D", Swizzle::SW_64KB_D, 8, 4, 1024, 1024, 8),
            ("R8G8B8A8 64K_S", Swizzle::SW_64KB_S, 4, 1, 256, 256, 8),
            ("R16G16B16A16 64K_D", Swizzle::SW_64KB_D, 8, 1, 256, 256, 8),
            ("R16G16B16A16 4K_D", Swizzle::SW_4KB_D, 8, 1, 256, 256, 9),
        ] {
            let l = layout_desc(swizzle, Dimension::Tex2d, w, h, 1, bpe, block, mips);
            let mut tiled = vec![0u8; l.size as usize];
            for (i, b) in tiled.iter_mut().enumerate() {
                *b = (i.wrapping_mul(173) ^ (i >> 6) ^ 0x3C) as u8;
            }
            let mut raw_buf = Vec::new();
            let mut out_len_total = 0usize;
            let mut inputs = Vec::new();
            let mut meta = Vec::new();
            for mip in 0..l.desc.mips {
                if !supports_with_xor_and_pipes(&l, mip, true, Pipes::SeriesX) {
                    continue;
                }
                let m = &l.mips[mip as usize];
                let row_bytes = m.width as usize * bpe as usize;
                let row_pitch = row_bytes.next_multiple_of(256);
                let out_bytes = (m.height as usize - 1) * row_pitch + row_bytes;
                let src_start = m.offset as usize;
                let src_len = required_source_bytes(&l, mip).unwrap() as usize;
                let raw_at = raw_buf.len().next_multiple_of(512);
                raw_buf.resize(raw_at + src_len, 0);
                raw_buf[raw_at..raw_at + src_len]
                    .copy_from_slice(&tiled[src_start..src_start + src_len]);
                let out_at = out_len_total.next_multiple_of(512);
                out_len_total = out_at + out_bytes;
                let p = parameters_for(&l, mip, row_pitch as u32, 0, Pipes::SeriesX, 0, true)
                    .expect("params");
                inputs.push(BatchInput {
                    raw_id: 1,
                    out_id: 2,
                    raw_at: raw_at as u64,
                    raw_bytes: src_len as u32,
                    out_at: out_at as u64,
                    out_bytes: out_bytes as u32,
                    params: p,
                });
                meta.push((mip, out_at, out_bytes, row_pitch));
            }
            assert!(inputs.len() >= 7, "{name}: expected at least 7 eligible mips");
            let plans = plan_dispatches(&inputs);
            // First batch packs up to 6 mips; remainder packs the rest into a second batch (or single).
            match &plans[0] {
                PlannedDispatch::Multi { indices, total_wgs, .. } => {
                    assert_eq!(indices.len(), MULTI_MAX_MIPS);
                    assert!(*total_wgs > 0 && *total_wgs <= MULTI_MAX_WGS);
                }
                _ => panic!("{name}: expected first plan to be a 6-mip Multi batch"),
            }
            assert_eq!(plans.len(), inputs.len().div_ceil(MULTI_MAX_MIPS));

            let mut out_buf = vec![0xCCu8; out_len_total];
            for plan in &plans {
                match plan {
                    PlannedDispatch::Single { index } => {
                        let inp = &inputs[*index];
                        let s = inp.raw_at as usize;
                        let d = inp.out_at as usize;
                        simulate_single_shader(
                            &inp.params,
                            &raw_buf[s..s + inp.raw_bytes as usize],
                            &mut out_buf[d..d + inp.out_bytes as usize],
                        );
                    }
                    PlannedDispatch::Multi {
                        raw_base,
                        out_base,
                        params,
                        total_wgs,
                        ..
                    } => {
                        simulate_multi_shader(
                            params,
                            *total_wgs,
                            &raw_buf[*raw_base as usize..],
                            &mut out_buf[*out_base as usize..],
                        );
                    }
                }
            }
            for &(mip, out_at, out_bytes, row_pitch) in &meta {
                let mut cpu = vec![0xCCu8; out_bytes];
                l.detile(&tiled, mip, 0, &mut cpu, row_pitch, 0)
                    .expect("CPU detile");
                assert_eq!(
                    &out_buf[out_at..out_at + out_bytes],
                    &cpu[..],
                    "{name} mip {mip} multi-mip output mismatch"
                );
            }
        }

        // 2. Incompatible buffers, different swizzle modes, and oversized (>65535 WGs)
        //    mips split cleanly and fall back to Single where appropriate.
        let l_bc7 = layout_desc(Swizzle::SW_64KB_S, Dimension::Tex2d, 512, 512, 1, 16, 4, 2);
        let l_bc1 = layout_desc(Swizzle::SW_64KB_S, Dimension::Tex2d, 512, 512, 1, 8, 4, 1);
        let l_huge = layout_desc(Swizzle::SW_64KB_S, Dimension::Tex2d, 16384, 16384, 1, 4, 1, 1);
        let p_bc7_0 = parameters_for(&l_bc7, 0, 2048, 0, Pipes::SeriesX, 0, true).unwrap();
        let p_bc7_1 = parameters_for(&l_bc7, 1, 1024, 0, Pipes::SeriesX, 0, true).unwrap();
        let p_bc1 = parameters_for(&l_bc1, 0, 1024, 0, Pipes::SeriesX, 0, true).unwrap();
        let p_huge = parameters_for(&l_huge, 0, 65536, 0, Pipes::SeriesX, 0, true).unwrap();
        assert!(BatchInput {
            raw_id: 1,
            out_id: 2,
            raw_at: 0,
            raw_bytes: 16384 * 16384 * 4,
            out_at: 0,
            out_bytes: 16384 * 16384 * 4,
            params: p_huge,
        }
        .multi_eligible()
        .is_none());

        let mixed = [
            BatchInput { raw_id: 1, out_id: 2, raw_at: 512, raw_bytes: 256 * 1024, out_at: 512, out_bytes: 256 * 1024, params: p_bc7_0 },
            BatchInput { raw_id: 1, out_id: 2, raw_at: 300 * 1024, raw_bytes: 128 * 1024, out_at: 300 * 1024, out_bytes: 128 * 1024, params: p_bc1 },
            BatchInput { raw_id: 1, out_id: 2, raw_at: 0, raw_bytes: 64 * 1024, out_at: 0, out_bytes: 64 * 1024, params: p_bc7_1 },
            BatchInput { raw_id: 9, out_id: 2, raw_at: 0, raw_bytes: 256 * 1024, out_at: 500 * 1024, out_bytes: 256 * 1024, params: p_bc7_0 },
            BatchInput { raw_id: 1, out_id: 2, raw_at: 0, raw_bytes: 16384 * 16384 * 4, out_at: 0, out_bytes: 16384 * 16384 * 4, params: p_huge },
        ];
        let plans = plan_dispatches(&mixed);
        assert_eq!(plans.len(), 4);
        // Items 0 and 2 share raw_id=1, out_id=2, and BC7 SW_64KB_S -> coalesced even out of order!
        match &plans[0] {
            PlannedDispatch::Multi { raw_base, out_base, indices, .. } => {
                assert_eq!(indices.as_slice(), &[0, 2]);
                assert_eq!(*raw_base, 0);
                assert_eq!(*out_base, 0);
            }
            _ => panic!("expected items 0 and 2 to coalesce"),
        }
        assert!(matches!(plans[1], PlannedDispatch::Single { index: 1 }));
        assert!(matches!(plans[2], PlannedDispatch::Single { index: 3 }));
        assert!(matches!(plans[3], PlannedDispatch::Single { index: 4 }));
    }

    #[test]
    #[ignore = "requires a D3D12 device"]
    fn gpu_matches_cpu_detile_byte_for_byte() {
        use windows::core::Interface;
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_BC1_UNORM, DXGI_FORMAT_BC3_UNORM, DXGI_FORMAT_BC4_UNORM,
            DXGI_FORMAT_BC5_UNORM, DXGI_FORMAT_BC6H_UF16, DXGI_FORMAT_BC7_UNORM,
            DXGI_FORMAT_R16G16B16A16_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
        };
        use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};

        // SAFETY: the device, queue, buffers and list live until the fence completes.
        unsafe {
            let mut debug = None;
            D3D12GetDebugInterface(&mut debug).expect("D3D12 debug layer");
            let debug: ID3D12Debug = debug.expect("D3D12 debug layer");
            debug.EnableDebugLayer();
            let mut device = None;
            D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device).expect("D3D12 device");
            let device: ID3D12Device = device.expect("D3D12 device");
            let messages: ID3D12InfoQueue = device.cast().expect("debug messages");
            messages.ClearStoredMessages();
            let pass = make_pass_for(&device).expect("detile shader");
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .expect("queue");

            fn resource(
                device: &ID3D12Device,
                heap_type: D3D12_HEAP_TYPE,
                desc: &D3D12_RESOURCE_DESC,
                state: D3D12_RESOURCE_STATES,
            ) -> ID3D12Resource {
                let heap = D3D12_HEAP_PROPERTIES {
                    Type: heap_type,
                    ..Default::default()
                };
                let mut out = None;
                // SAFETY: heap and resource descriptions are valid and out holds the returned COM pointer.
                unsafe {
                    device.CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        desc,
                        state,
                        None,
                        &mut out,
                    )
                }
                .expect("resource");
                out.expect("created resource")
            }

            fn buffer(
                device: &ID3D12Device,
                heap_type: D3D12_HEAP_TYPE,
                size: u64,
                flags: D3D12_RESOURCE_FLAGS,
                state: D3D12_RESOURCE_STATES,
            ) -> ID3D12Resource {
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: size,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    Flags: flags,
                    ..Default::default()
                };
                resource(device, heap_type, &desc, state)
            }

            fn copy_location(
                resource: &ID3D12Resource,
                subresource: u32,
                footprint: Option<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>,
            ) -> D3D12_TEXTURE_COPY_LOCATION {
                let (kind, location) = match footprint {
                    Some(footprint) => (
                        D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        D3D12_TEXTURE_COPY_LOCATION_0 {
                            PlacedFootprint: footprint,
                        },
                    ),
                    None => (
                        D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        D3D12_TEXTURE_COPY_LOCATION_0 {
                            SubresourceIndex: subresource,
                        },
                    ),
                };
                D3D12_TEXTURE_COPY_LOCATION {
                    // SAFETY: the union borrows this live COM resource through command recording.
                    pResource: unsafe { std::mem::transmute_copy(resource) },
                    Type: kind,
                    Anonymous: location,
                }
            }

            for (width, height, bpe, block, swizzle, format) in [
                (512, 512, 8, 4, Swizzle::SW_256B_S, DXGI_FORMAT_BC1_UNORM),
                (512, 512, 16, 4, Swizzle::SW_256B_D, DXGI_FORMAT_BC3_UNORM),
                (512, 512, 8, 4, Swizzle::SW_64KB_S, DXGI_FORMAT_BC4_UNORM),
                (512, 512, 16, 4, Swizzle::SW_64KB_S, DXGI_FORMAT_BC5_UNORM),
                (1024, 1024, 8, 4, Swizzle::SW_64KB_D, DXGI_FORMAT_BC1_UNORM),
                (1024, 1024, 16, 4, Swizzle::SW_64KB_S, DXGI_FORMAT_BC7_UNORM),
                (384, 256, 16, 4, Swizzle::SW_4KB_S, DXGI_FORMAT_BC6H_UF16),
                (512, 512, 8, 4, Swizzle::SW_4KB_D, DXGI_FORMAT_BC4_UNORM),
                (256, 256, 4, 1, Swizzle::SW_64KB_S, DXGI_FORMAT_R8G8B8A8_UNORM),
                (256, 256, 8, 1, Swizzle::SW_64KB_D, DXGI_FORMAT_R16G16B16A16_UNORM),
            ] {
                let layout =
                    layout_desc(swizzle, Dimension::Tex2d, width, height, 1, bpe, block, 1);
                assert!(supports(&layout, 0));
                let m = &layout.mips[0];
                let row_bytes = m.width as usize * bpe as usize;
                let row_pitch = row_bytes.next_multiple_of(256);
                let output_bytes = row_pitch * m.height as usize;
                let texture_desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: width as u64,
                    Height: height,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                    ..Default::default()
                };
                let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
                device.GetCopyableFootprints(
                    &texture_desc,
                    0,
                    1,
                    0,
                    Some(&mut footprint),
                    None,
                    None,
                    None,
                );
                assert_eq!(footprint.Footprint.RowPitch as usize, row_pitch);
                let texture = resource(
                    &device,
                    D3D12_HEAP_TYPE_DEFAULT,
                    &texture_desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                );
                let raw = buffer(
                    &device,
                    D3D12_HEAP_TYPE_UPLOAD,
                    layout.size,
                    D3D12_RESOURCE_FLAG_NONE,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                );
                let make_output = |size| {
                    Some(buffer(
                        &device,
                        D3D12_HEAP_TYPE_DEFAULT,
                        size,
                        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                        D3D12_RESOURCE_STATE_COMMON,
                    ))
                };
                let (first, first_at, first_scratch) =
                    output_buffer(output_bytes as u64, make_output).expect("first scratch output");
                let (output, output_at, scratch) =
                    output_buffer(output_bytes as u64, make_output).expect("scratch output");
                assert_ne!(output_at, 0, "test a nonzero scratch offset");
                assert!(Arc::ptr_eq(&first_scratch, &scratch));
                let readback = buffer(
                    &device,
                    D3D12_HEAP_TYPE_READBACK,
                    output_bytes as u64,
                    D3D12_RESOURCE_FLAG_NONE,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                );
                let mut tiled = vec![0u8; layout.size as usize];
                let mut seed = 0x9e37_79b9u32;
                for byte in &mut tiled {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    *byte = seed as u8;
                }
                let mut ptr = std::ptr::null_mut();
                raw.Map(0, None, Some(&mut ptr)).expect("map upload");
                std::ptr::copy_nonoverlapping(tiled.as_ptr(), ptr.cast::<u8>(), tiled.len());
                raw.Unmap(0, None);
                let params = parameters_for(
                    &layout,
                    0,
                    row_pitch as u32,
                    0,
                    Pipes::SeriesX,
                    0,
                    true,
                )
                .expect("parameters");
                let prepared = Prepared {
                    raw,
                    raw_at: 0,
                    raw_bytes: layout.size as u32,
                    output,
                    output_end: output_at + output_bytes as u64,
                    _scratch: scratch,
                    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: output_at,
                        ..footprint
                    },
                    params,
                };
                let alloc: ID3D12CommandAllocator = device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .expect("allocator");
                let list: ID3D12GraphicsCommandList = device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
                    .expect("list");
                let texture_location = copy_location(&texture, 0, None);
                let readback_location = copy_location(&readback, 0, Some(footprint));
                // Two independent detiles overwrite the same subresource.
                // A reversed copy order would leave zeros in the readback.
                let zeros = buffer(
                    &device,
                    D3D12_HEAP_TYPE_UPLOAD,
                    layout.size,
                    D3D12_RESOURCE_FLAG_NONE,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                );
                zeros.Map(0, None, Some(&mut ptr)).expect("map zeros");
                std::ptr::write_bytes(ptr.cast::<u8>(), 0, tiled.len());
                zeros.Unmap(0, None);
                let previous = Prepared {
                    raw: zeros,
                    raw_at: 0,
                    raw_bytes: layout.size as u32,
                    output: first,
                    output_end: first_at + output_bytes as u64,
                    _scratch: first_scratch,
                    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: first_at,
                        ..footprint
                    },
                    params: prepared.params,
                };
                let wave = [previous, prepared];
                record_wave_with(Some(&pass), &list, &wave, true, Some, |d| {
                    let from = copy_location(&d.output, 0, Some(d.footprint));
                    list.CopyTextureRegion(&texture_location, 0, 0, 0, &from, None);
                });
                list.ResourceBarrier(&[crate::host::transition(
                    &texture,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                list.CopyTextureRegion(&readback_location, 0, 0, 0, &texture_location, None);
                list.Close().expect("close");
                queue.ExecuteCommandLists(&[Some(list.cast().expect("command list"))]);
                let fence: ID3D12Fence =
                    device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("fence");
                let event = CreateEventW(None, false, false, None).expect("event");
                queue.Signal(&fence, 1).expect("signal");
                fence.SetEventOnCompletion(1, event).expect("fence event");
                WaitForSingleObject(event, INFINITE);
                let _ = CloseHandle(event);

                let mut expected = vec![0u8; row_bytes * m.height as usize];
                layout
                    .detile(&tiled, 0, 0, &mut expected, row_bytes, 0)
                    .expect("CPU detile");
                let mut ptr = std::ptr::null_mut();
                readback.Map(0, None, Some(&mut ptr)).expect("map readback");
                let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), output_bytes);
                for y in 0..m.height as usize {
                    assert_eq!(
                        &bytes[y * row_pitch..y * row_pitch + row_bytes],
                        &expected[y * row_bytes..(y + 1) * row_bytes],
                        "{width}x{height} {bpe}B swizzle {:?}, row {y}",
                        swizzle
                    );
                }
                readback.Unmap(0, None);
                let mut errors = Vec::new();
                for i in 0..messages.GetNumStoredMessages() {
                    let mut size = 0;
                    if messages.GetMessage(i, None, &mut size).is_err() || size == 0 {
                        continue;
                    }
                    let mut storage = vec![0u64; size.div_ceil(8)];
                    let message = storage.as_mut_ptr().cast::<D3D12_MESSAGE>();
                    if messages.GetMessage(i, Some(message), &mut size).is_ok()
                        && (*message).Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0
                    {
                        let text = std::slice::from_raw_parts(
                            (*message).pDescription,
                            (*message).DescriptionByteLength,
                        );
                        errors.push(String::from_utf8_lossy(text).into_owned());
                    }
                }
                assert!(
                    errors.is_empty(),
                    "D3D12 debug errors for {width}x{height} {bpe}B {:?}: {errors:?}",
                    swizzle
                );
                messages.ClearStoredMessages();
            }

            // Also verify a 6-mip chain (non-tail + packed 64 KiB mip-tail) through
            // the coalesced multi-mip compute pass on a live D3D12 device.
            let chain = layout_with(Swizzle::SW_64KB_S, Dimension::Tex2d, 512, 512, 1, 16, 6);
            let tex_desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 512,
                Height: 512,
                DepthOrArraySize: 1,
                MipLevels: 6,
                Format: DXGI_FORMAT_BC7_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                ..Default::default()
            };
            let mut footprints = [D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); 6];
            let mut mip_rows = [0u32; 6];
            let mut row_sizes = [0u64; 6];
            let mut total_rb = 0u64;
            device.GetCopyableFootprints(
                &tex_desc,
                0,
                6,
                0,
                Some(footprints.as_mut_ptr()),
                Some(mip_rows.as_mut_ptr()),
                Some(row_sizes.as_mut_ptr()),
                Some(&mut total_rb),
            );
            let texture = resource(
                &device,
                D3D12_HEAP_TYPE_DEFAULT,
                &tex_desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
            );
            let raw = buffer(
                &device,
                D3D12_HEAP_TYPE_UPLOAD,
                chain.size,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            );
            let mut tiled = vec![0u8; chain.size as usize];
            let mut seed = 0x517c_c1b7u32;
            for byte in &mut tiled {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                *byte = seed as u8;
            }
            let mut ptr = std::ptr::null_mut();
            raw.Map(0, None, Some(&mut ptr)).expect("map chain upload");
            std::ptr::copy_nonoverlapping(tiled.as_ptr(), ptr.cast::<u8>(), tiled.len());
            raw.Unmap(0, None);
            let make_output = |size| {
                Some(buffer(
                    &device,
                    D3D12_HEAP_TYPE_DEFAULT,
                    size,
                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COMMON,
                ))
            };
            let mut wave: Vec<(u32, Prepared)> = Vec::with_capacity(6);
            for mip in 0..6u32 {
                let m = &chain.mips[mip as usize];
                let fp = footprints[mip as usize];
                let out_bytes = u64::from(fp.Footprint.RowPitch) * u64::from(mip_rows[mip as usize]);
                let (output, output_at, scratch) =
                    output_buffer(out_bytes, make_output).expect("chain scratch");
                let params = parameters_for(
                    &chain,
                    mip,
                    fp.Footprint.RowPitch,
                    0,
                    Pipes::SeriesX,
                    0,
                    true,
                )
                .expect("chain params");
                wave.push((
                    mip,
                    Prepared {
                        raw: raw.clone(),
                        raw_at: m.offset,
                        raw_bytes: required_source_bytes(&chain, mip).unwrap() as u32,
                        output,
                        output_end: output_at + out_bytes,
                        _scratch: scratch,
                        footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: output_at,
                            ..fp
                        },
                        params,
                    },
                ));
            }
            let readback = buffer(
                &device,
                D3D12_HEAP_TYPE_READBACK,
                total_rb,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            );
            let alloc: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .expect("allocator");
            let list: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
                .expect("list");
            record_wave_with(Some(&pass), &list, &wave, true, |(_, p)| Some(p), |(mip, p)| {
                let to = copy_location(&texture, *mip, None);
                let from = copy_location(&p.output, 0, Some(p.footprint));
                list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            });
            list.ResourceBarrier(&[crate::host::transition(
                &texture,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            for mip in 0..6u32 {
                let to = copy_location(&readback, 0, Some(footprints[mip as usize]));
                let from = copy_location(&texture, mip, None);
                list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            }
            list.Close().expect("close chain");
            queue.ExecuteCommandLists(&[Some(list.cast().expect("command list"))]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("fence");
            let event = CreateEventW(None, false, false, None).expect("event");
            queue.Signal(&fence, 1).expect("signal");
            fence.SetEventOnCompletion(1, event).expect("fence event");
            WaitForSingleObject(event, INFINITE);
            let _ = CloseHandle(event);

            let mut ptr = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut ptr)).expect("map chain readback");
            let rb = std::slice::from_raw_parts(ptr.cast::<u8>(), total_rb as usize);
            for mip in 0..6u32 {
                let fp = footprints[mip as usize];
                let rows = mip_rows[mip as usize] as usize;
                let row_bytes = row_sizes[mip as usize] as usize;
                let pitch = fp.Footprint.RowPitch as usize;
                let mut expected = vec![0u8; row_bytes * rows];
                chain
                    .detile(&tiled, mip, 0, &mut expected, row_bytes, 0)
                    .expect("CPU chain detile");
                for y in 0..rows {
                    let at = fp.Offset as usize + y * pitch;
                    assert_eq!(
                        &rb[at..at + row_bytes],
                        &expected[y * row_bytes..(y + 1) * row_bytes],
                        "multi-mip BC7 mip {mip} row {y}"
                    );
                }
            }
            readback.Unmap(0, None);
            let mut chain_errors = Vec::new();
            for i in 0..messages.GetNumStoredMessages() {
                let mut size = 0;
                if messages.GetMessage(i, None, &mut size).is_err() || size == 0 {
                    continue;
                }
                let mut storage = vec![0u64; size.div_ceil(8)];
                let message = storage.as_mut_ptr().cast::<D3D12_MESSAGE>();
                if messages.GetMessage(i, Some(message), &mut size).is_ok()
                    && (*message).Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0
                {
                    let text = std::slice::from_raw_parts(
                        (*message).pDescription,
                        (*message).DescriptionByteLength,
                    );
                    chain_errors.push(String::from_utf8_lossy(text).into_owned());
                }
            }
            assert!(
                chain_errors.is_empty(),
                "D3D12 debug errors for 6-mip BC7 multi-mip chain: {chain_errors:?}"
            );
            messages.ClearStoredMessages();
        }
    }

    #[test]
    fn xor_parameters_vary_across_array_slices() {
        let layout = layout_desc(Swizzle::SW_64KB_S_X, Dimension::Tex2d, 256, 256, 1, 16, 4, 1);
        let pitch = 256 / 4 * 16;
        let p0 = parameters_for(&layout, 0, pitch, 0, Pipes::SeriesX, 0, true).expect("slice 0 params");
        let p1 = parameters_for(&layout, 0, pitch, 1, Pipes::SeriesX, 0, true).expect("slice 1 params");
        assert_ne!(
            p0.xor_base(),
            p1.xor_base(),
            "GFX10.3 XOR swizzle Z-fold must differ between slice 0 and slice 1"
        );
    }
}
