//! Texture layouts of the console GPU (RDNA2, GFX10.3): a texture's size and
//! alignment, where each mip and array slice starts, the address of each
//! element, and copies between tiled memory and linear rows.
//!
//! Units: an element is a texel, or a 4x4 block of a block-compressed
//! format. Mips of one array slice (or one depth slab of a thick 3D texture)
//! are stored together, smallest first: the mip tail (the small mips sharing
//! one block) at offset 0, mip 0 last.
//!
//! The algorithm follows AMD's address library (addrlib), as shipped in Mesa
//! under `src/amd/addrlib`: block dimensions, mip placement and mip tails
//! from `gfx10addrlib.cpp` and `addrlib2.cpp`
//! (`ComputeSurfaceInfoMacroTiled`, `ComputeThinBlockDimension`,
//! `GetMipTailDim`, `GetMaxNumMipsInTail`, `HwlComputeSurfaceInfoLinear`,
//! `ComputeSurfaceAddrFromCoordMacroTiled`), and the 256-byte micro tile
//! patterns in `MICRO` from `gfx10SwizzlePattern.h` (the RB+ tables, as on
//! RDNA2). addrlib carries this notice:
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

use std::sync::LazyLock;
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;

/// A swizzle mode, by its hardware number (addrlib's `ADDR_SW_*` order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Swizzle(pub u32);

impl Swizzle {
    pub const LINEAR: Swizzle = Swizzle(0);
    pub const SW_256B_S: Swizzle = Swizzle(1);
    pub const SW_256B_D: Swizzle = Swizzle(2);
    pub const SW_4KB_S: Swizzle = Swizzle(5);
    pub const SW_4KB_D: Swizzle = Swizzle(6);
    pub const SW_64KB_S: Swizzle = Swizzle(9);
    pub const SW_64KB_D: Swizzle = Swizzle(10);
    pub const SW_64KB_S_T: Swizzle = Swizzle(17);
    pub const SW_64KB_D_T: Swizzle = Swizzle(18);
    pub const SW_4KB_S_X: Swizzle = Swizzle(21);
    pub const SW_4KB_D_X: Swizzle = Swizzle(22);
    pub const SW_4KB_R_X: Swizzle = Swizzle(23);
    pub const SW_64KB_Z_X: Swizzle = Swizzle(24);
    pub const SW_64KB_S_X: Swizzle = Swizzle(25);
    pub const SW_64KB_D_X: Swizzle = Swizzle(26);
    pub const SW_64KB_R_X: Swizzle = Swizzle(27);

    /// log2 of the block size in bytes (0 for linear); `None` for modes
    /// GFX10 does not have.
    pub fn block_log2(self) -> Option<u32> {
        Some(match self.0 {
            0 => 0,
            1 | 2 => 8,
            5 | 6 | 21..=23 => 12,
            9 | 10 | 17 | 18 | 24..=27 => 16,
            _ => return None,
        })
    }

    fn standard(self) -> bool {
        matches!(self.0, 1 | 5 | 9 | 17 | 21 | 25)
    }

    fn display(self) -> bool {
        matches!(self.0, 2 | 6 | 10 | 18 | 22 | 26)
    }

    fn z_order(self) -> bool {
        self.0 == 24
    }

    /// Pipe and bank XOR modes (`_T`, `_X`): their addresses depend on the
    /// GPU's pipe configuration.
    pub fn xor(self) -> bool {
        self.0 >= 16
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dimension {
    Tex1d,
    Tex2d,
    Tex3d,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The description makes no texture (zero size, bad element size, a
    /// mode this dimension cannot use, too many mips).
    Invalid,
    /// A valid layout whose addressing is not implemented here.
    Unsupported,
    /// A buffer is smaller than the layout or the rows need.
    TooSmall,
}

/// One plane of a texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Desc {
    pub dimension: Dimension,
    /// In texels.
    pub width: u32,
    pub height: u32,
    /// Depth of a 3D texture, else the array size.
    pub depth: u32,
    pub mips: u32,
    /// 1, 2, 4, 8 or 16.
    pub element_bytes: u32,
    /// Texels per element side: 1, or 4 for block compression.
    pub block: u32,
    pub samples: u32,
    pub swizzle: Swizzle,
}

/// Elements along one side of mip `mip`, as data and copies see it: texels
/// halve rounding down (to at least 1), then round up to whole elements.
fn dim(texels: u32, mip: u32, block: u32) -> u32 {
    (texels >> mip).max(1).div_ceil(block)
}

/// Elements along one side of mip `mip` for placement (padding, tail,
/// offsets): addrlib halves mip 0's elements rounding up, which can be one
/// more than [`dim`] for odd sizes.
fn padded_dim(texels: u32, mip: u32, block: u32) -> u32 {
    texels.max(1).div_ceil(block).div_ceil(1 << mip)
}

/// Where one mip lives inside a slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mip {
    /// Size in elements (depth 1 unless the texture is 3D).
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    /// Padded size in elements: whole blocks, or the tail's share of one.
    pub pitch: u32,
    pub rows: u32,
    pub depth_pitch: u32,
    /// Byte offset of its first block in the slice (0 in the tail).
    pub offset: u64,
    /// In the mip tail: byte offset inside the tail block and the element
    /// position the mip starts at.
    pub tail: Option<Tail>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tail {
    pub offset: u32,
    pub x: u32,
    pub y: u32,
    pub z: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub desc: Desc,
    /// Block dimensions in elements (linear: the pitch alignment, 1, 1).
    pub block: [u32; 3],
    /// Log2 of each block dimension for coordinate shifts.
    block_log2: [u32; 3],
    /// 3D blocks span `block[2]` depth slices (GFX10 3D `S` and `D` modes).
    pub thick: bool,
    /// Array slices, depth slices (thin and linear 3D), or depth slabs of
    /// `block[2]` slices (thick 3D), each holding the whole mip chain.
    pub slices: u32,
    /// Bytes of one slice: its whole mip chain.
    pub slice_size: u64,
    pub size: u64,
    pub alignment: u64,
    /// The first mip in the tail; `mips.len()` without one.
    pub first_tail_mip: u32,
    pub mips: Vec<Mip>,
    /// Precomputed block-local byte offsets and strip plan; `None` for linear
    /// and unsupported modes.
    table: Option<TableRef>,
}

/// Coalesced multi-row strip geometry inside a macro-tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StripKind {
    /// 4 consecutive rows × 16 bytes form one contiguous 64-byte cache line
    /// (all 5 thin Standard `_S` element sizes, plus 2B and 4B Display `_D`).
    Rows4x16,
    /// 2 consecutive rows × 32 bytes form one contiguous 64-byte cache line
    /// (16B Display `_D`).
    Rows2x32,
    /// 2 consecutive rows × 16 bytes form one contiguous 32-byte chunk
    /// (8B Display `_D`).
    Rows2x16,
    /// One row at a time in `run_bytes` chunks.
    SingleRow,
}

/// Precomputed per-axis byte offsets and macro-tile copy plan for one
/// `(kind, element_log2, block_log2)` combination.
struct SwizzleTable {
    /// Byte offsets inside a block for coordinates along X, Y, and Z.
    axes: [Box<[u32]>; 3],
    /// Contiguous X run length in bytes (`4`, `8`, `16`, or `32`).
    run_bytes: usize,
    /// Elements per contiguous X run.
    run_elems: usize,
    /// Aligned X run byte offsets inside a macro-tile divided by `run_bytes`.
    col_runs: Box<[u16]>,
    /// Aligned X run byte offsets inside a macro-tile divided by 64 (`Rows4x16`,
    /// `Rows2x32`) or 32 (`Rows2x16`); empty for `SingleRow`.
    col_strips: Box<[u16]>,
    strip: StripKind,
}

#[derive(Clone, Copy)]
struct TableRef(&'static SwizzleTable);

impl PartialEq for TableRef {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

impl Eq for TableRef {}

impl std::fmt::Debug for TableRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwizzleTable")
            .field("run_bytes", &self.0.run_bytes)
            .field("strip", &self.0.strip)
            .finish()
    }
}

impl SwizzleTable {
    fn build(kind: usize, element_log2: u32, block_log2: u32) -> Self {
        let axes =
            pattern(kind, element_log2, block_log2).map(|bits| spread(&bits).into_boxed_slice());
        let elem_bytes = 1usize << element_log2;
        let bw = axes[0].len();
        let bh = axes[1].len();
        let mut run_elems = 1usize;
        while run_elems * 2 <= bw && axes[0][run_elems] as usize == run_elems * elem_bytes {
            run_elems *= 2;
        }
        let mut run_bytes = run_elems * elem_bytes;
        let runs_valid = run_bytes.is_power_of_two()
            && matches!(run_bytes, 4 | 8 | 16 | 32)
            && bw.is_multiple_of(run_elems)
            && (0..bw / run_elems).all(|c| {
                let base = axes[0][c * run_elems];
                (base as usize).is_multiple_of(run_bytes)
                    && (0..run_elems)
                        .all(|k| axes[0][c * run_elems + k] == base + (k * elem_bytes) as u32)
            })
            && axes[1]
                .iter()
                .all(|&o| (o as usize).is_multiple_of(run_bytes))
            && axes[2]
                .iter()
                .all(|&o| (o as usize).is_multiple_of(run_bytes));
        if !runs_valid {
            run_elems = 1;
            run_bytes = elem_bytes;
        }
        let col_runs: Box<[u16]> = (0..bw / run_elems)
            .map(|c| (axes[0][c * run_elems] as usize / run_bytes) as u16)
            .collect();

        let matches_strip = |rows: usize, strip_bytes: usize| {
            runs_valid
                && run_bytes * rows == strip_bytes
                && bh >= rows
                && bh.is_multiple_of(rows)
                && axes[0]
                    .iter()
                    .step_by(run_elems)
                    .all(|&o| (o as usize).is_multiple_of(strip_bytes))
                && (0..bh).step_by(rows).all(|y| {
                    let base = axes[1][y];
                    (base as usize).is_multiple_of(strip_bytes)
                        && (1..rows).all(|k| axes[1][y + k] == base + (k * run_bytes) as u32)
                })
        };
        let (strip, strip_div) = if run_bytes == 16 && matches_strip(4, 64) {
            (StripKind::Rows4x16, 64)
        } else if run_bytes == 32 && matches_strip(2, 64) {
            (StripKind::Rows2x32, 64)
        } else if run_bytes == 16 && matches_strip(2, 32) {
            (StripKind::Rows2x16, 32)
        } else {
            (StripKind::SingleRow, 0)
        };
        let col_strips: Box<[u16]> = if strip_div != 0 {
            (0..bw / run_elems)
                .map(|c| (axes[0][c * run_elems] as usize / strip_div) as u16)
                .collect()
        } else {
            Box::from([])
        };
        Self {
            axes,
            run_bytes,
            run_elems,
            col_runs,
            col_strips,
            strip,
        }
    }
}

/// All 3 kinds × 5 element sizes × 3 block sizes (256 B, 4 KiB, 64 KiB).
static SWIZZLE_TABLES: LazyLock<[[[SwizzleTable; 3]; 5]; 3]> = LazyLock::new(|| {
    std::array::from_fn(|kind| {
        std::array::from_fn(|elem_log2| {
            std::array::from_fn(|block_idx| {
                SwizzleTable::build(kind, elem_log2 as u32, 8 + 4 * block_idx as u32)
            })
        })
    })
});

fn swizzle_table(kind: usize, element_log2: u32, block_log2: u32) -> TableRef {
    let block_idx = ((block_log2 - 8) / 4) as usize;
    TableRef(&SWIZZLE_TABLES[kind][element_log2 as usize][block_idx])
}

/// Micro tile (256 bytes) patterns by log2 of the element size: for each
/// address bit, the element coordinate bit it takes (`x0`, `y1`, `z0`...),
/// `--` for the bits inside an element. Thin `S`, thin `D`, thick `S`
/// (also the `D` 3D modes). From addrlib's `GFX10_SW_256_S_RBPLUS`,
/// `GFX10_SW_256_D_RBPLUS` and `GFX10_SW_4K_S3_RBPLUS` patterns; the larger
/// blocks add bits Y, X (thin) or Y, X, Z (thick) in turn.
const MICRO: [[&[u8; 16]; 5]; 3] = [
    [
        b"x0x1x2x3y0y1y2y3",
        b"--x0x1x2y0y1y2x3",
        b"----x0x1y0y1y2x2",
        b"------x0y0y1x1x2",
        b"--------y0y1x0x1",
    ],
    [
        b"x0x1x2y1y0y2x3y3",
        b"--x0x1x2y0y1y2x3",
        b"----x0x1y0y1x2y2",
        b"------x0y0x1x2y1",
        b"--------x0y0x1y1",
    ],
    [
        b"x0x1z0y0z1y1x2z2",
        b"--x0z0y0z1y1x1z2",
        b"----x0y0z0y1x1z1",
        b"------x0z0y0x1z1",
        b"--------z0y0x0z1",
    ],
];

/// For each axis, the address bit each coordinate bit lands on.
fn pattern(kind: usize, element_log2: u32, block_log2: u32) -> [Vec<u32>; 3] {
    let mut axes: [Vec<u32>; 3] = Default::default();
    let micro = MICRO[kind][element_log2 as usize];
    for bit in 0..8u32 {
        let (axis, index) = (micro[2 * bit as usize], micro[2 * bit as usize + 1]);
        let axis = match axis {
            b'x' => 0,
            b'y' => 1,
            b'z' => 2,
            _ => continue,
        };
        let index = usize::from(index - b'0');
        let to = &mut axes[axis];
        if to.len() <= index {
            to.resize(index + 1, 0);
        }
        to[index] = bit;
    }
    let order: &[usize] = if kind == 2 { &[1, 0, 2] } else { &[1, 0] };
    for (bit, axis) in (8..block_log2).zip(order.iter().cycle()) {
        axes[*axis].push(bit);
    }
    axes
}

/// Byte offsets inside a block for coordinates 0..2^bits of one axis.
fn spread(bits: &[u32]) -> Vec<u32> {
    (0..1u32 << bits.len())
        .map(|c| {
            bits.iter()
                .enumerate()
                .map(|(i, &to)| ((c >> i) & 1) << to)
                .sum()
        })
        .collect()
}

const MAX_MIPS: u32 = 16;

/// The largest width, height and depth (or array size) accepted, in texels.
/// GFX10's image descriptors hold at most 16384 texels per side, so no
/// texture the GPU can use is refused. The bound also keeps every size
/// computed below within `u64` (and its `u32` steps), which unchecked
/// values from a title would otherwise overflow.
const MAX_EXTENT: u32 = 1 << 14;

/// 256-byte micro tile dimensions by log2 element size, 2D and 3D.
const BLOCK_256_2D: [[u32; 2]; 5] = [[16, 16], [16, 8], [8, 8], [8, 4], [4, 4]];
const BLOCK_256_3D: [[u32; 3]; 5] = [[8, 4, 8], [4, 4, 8], [4, 4, 4], [4, 2, 4], [2, 2, 4]];
const BLOCK_1K_3D: [[u32; 3]; 5] = [[16, 8, 8], [8, 8, 8], [8, 8, 4], [8, 4, 4], [4, 4, 4]];

impl Layout {
    pub fn new(desc: &Desc) -> Result<Layout, Error> {
        let d = *desc;
        let block_log2 = d.swizzle.block_log2().ok_or(Error::Invalid)?;
        let valid = (1..=MAX_EXTENT).contains(&d.width)
            && (1..=MAX_EXTENT).contains(&d.height)
            && (1..=MAX_EXTENT).contains(&d.depth)
            && (1..=MAX_MIPS).contains(&d.mips)
            && d.element_bytes.is_power_of_two()
            && d.element_bytes <= 16
            && matches!(d.block, 1 | 4)
            && d.samples.is_power_of_two()
            && d.samples <= 8
            && (d.samples == 1 || (d.dimension == Dimension::Tex2d && d.mips == 1))
            && (d.dimension != Dimension::Tex1d || d.height == 1)
            && (d.dimension != Dimension::Tex3d
                || matches!(d.swizzle.0, 0 | 5 | 9 | 17 | 21 | 24..=27));
        if !valid {
            return Err(Error::Invalid);
        }
        if block_log2 == 0 {
            Ok(Layout::linear(d))
        } else {
            Ok(Layout::tiled(d, block_log2))
        }
    }

    /// `HwlComputeSurfaceInfoLinear`: rows aligned to 256 bytes, mips packed
    /// smallest first, a 3D texture's depth slices each hold the chain.
    fn linear(d: Desc) -> Layout {
        let bpe = u64::from(d.element_bytes);
        let align = 256 / d.element_bytes;
        let three_d = d.dimension == Dimension::Tex3d;
        let mut mips = vec![];
        let mut offset = 0;
        for i in (0..d.mips).rev() {
            let h = padded_dim(d.height, i, d.block);
            let pitch = padded_dim(d.width, i, d.block).next_multiple_of(align);
            mips.push(Mip {
                width: dim(d.width, i, d.block),
                height: dim(d.height, i, d.block),
                depth: if three_d { dim(d.depth, i, 1) } else { 1 },
                pitch,
                rows: h,
                depth_pitch: if three_d { d.depth } else { 1 },
                offset,
                tail: None,
            });
            offset += u64::from(pitch) * u64::from(h) * bpe;
        }
        mips.reverse();
        Layout {
            desc: d,
            block: [align, 1, 1],
            block_log2: [align.trailing_zeros(), 0, 0],
            thick: false,
            slices: d.depth,
            slice_size: offset,
            size: offset * u64::from(d.depth),
            alignment: 256,
            first_tail_mip: d.mips,
            mips,
            table: None,
        }
    }

    fn tiled(d: Desc, block_log2: u32) -> Layout {
        let element_log2 = d.element_bytes.trailing_zeros();
        let bpe = u64::from(d.element_bytes);
        let block_bytes = 1u64 << block_log2;
        let thick = d.dimension == Dimension::Tex3d && (d.swizzle.standard() || d.swizzle.display());
        let block = if thick {
            // ComputeThickBlockDimension
            let amp = (block_log2 - 10) / 3;
            let rest = (block_log2 - 10) % 3;
            let b = BLOCK_1K_3D[element_log2 as usize];
            [b[0] << amp, b[1] << (amp + rest / 2), b[2] << (amp + u32::from(rest != 0))]
        } else {
            // ComputeThinBlockDimension
            let samples_log2 = d.samples.trailing_zeros();
            let elements_log2 = block_log2 - element_log2 - samples_log2;
            let wide = samples_log2 & 1 == 0 || block_log2 & 1 != 0;
            let w = (elements_log2 + u32::from(wide)) / 2;
            [1 << w, 1 << (elements_log2 - w), 1]
        };
        let padded_depth = d.depth.next_multiple_of(block[2]);
        let slices = padded_depth / block[2];
        // Each thick slab repeats the whole chain (oVolkra, VIctory-MA #991,
        // upstream#4123). Thin layouts have one depth slice per slab.
        let slab_depth = u64::from(block[2]);
        let three_d = d.dimension == Dimension::Tex3d;
        // Mip depths placed by a thick layout (thin ones store depth as
        // slices).
        let mip_depth = |i: u32| if thick { padded_dim(d.depth, i, 1) } else { 1 };
        let depth_of = |i: u32| if three_d { dim(d.depth, i, 1) } else { 1 };
        let (width, height) = (|i| dim(d.width, i, d.block), |i| dim(d.height, i, d.block));
        let padded = |i| (padded_dim(d.width, i, d.block), padded_dim(d.height, i, d.block));
        let table = (!d.swizzle.xor() && d.samples == 1).then(|| {
            let kind = if thick {
                2
            } else {
                usize::from(d.swizzle.display())
            };
            swizzle_table(kind, element_log2, block_log2)
        });
        let mut mips = Vec::with_capacity(d.mips as usize);
        let mut first_tail_mip = d.mips;
        let mut slice_size = 0u64;
        if d.mips == 1 {
            mips.push(Mip {
                width: width(0),
                height: height(0),
                depth: depth_of(0),
                pitch: width(0).next_multiple_of(block[0]),
                rows: height(0).next_multiple_of(block[1]),
                depth_pitch: if three_d { padded_depth } else { 1 },
                offset: 0,
                tail: None,
            });
            slice_size = u64::from(mips[0].pitch)
                * u64::from(mips[0].rows)
                * slab_depth
                * bpe
                * u64::from(d.samples);
        } else {
            // GetMipTailDim: the largest mip the tail takes.
            let mut tail_max = block;
            if thick {
                match block_log2 % 3 {
                    0 => tail_max[1] >>= 1,
                    1 => tail_max[0] >>= 1,
                    _ => tail_max[2] >>= 1,
                }
            } else {
                tail_max[0] >>= 1;
            }
            // GetMaxNumMipsInTail; 256-byte blocks have no tail
            // (`ComputeSurfaceInfoMicroTiled`).
            let effective = if thick {
                block_log2 - (block_log2 - 8) / 3
            } else {
                block_log2
            };
            let max_in_tail = match effective {
                8 => 0,
                9..=11 => 1 + (1 << (effective - 9)),
                _ => effective - 4,
            };
            // dsMipmapHtileFix: 8- and 16-bit depth enter the tail as 32-bit.
            let mut fixed = tail_max;
            if d.swizzle.z_order() && element_log2 <= 1 {
                let b = BLOCK_256_2D[element_log2 as usize];
                fixed[0] /= b[0] / BLOCK_256_2D[2][0];
                fixed[1] /= b[1] / BLOCK_256_2D[2][1];
            }
            let mut sizes = [0u64; MAX_MIPS as usize];
            for i in 0..d.mips {
                let (w, h) = padded(i);
                // IsInMipTail permits deep mips to span several slabs.
                if w <= fixed[0] && h <= fixed[1] && d.mips - i <= max_in_tail {
                    first_tail_mip = i;
                    slice_size += block_bytes;
                    break;
                }
                let pitch = w.next_multiple_of(block[0]);
                let rows = h.next_multiple_of(block[1]);
                let depth = mip_depth(i).next_multiple_of(block[2]);
                let mip_bytes = u64::from(pitch) * u64::from(rows) * slab_depth * bpe;
                slice_size += mip_bytes;
                sizes[i as usize] = mip_bytes;
                mips.push(Mip {
                    width: width(i),
                    height: height(i),
                    depth: depth_of(i),
                    pitch,
                    rows,
                    depth_pitch: if three_d { depth } else { 1 },
                    offset: 0,
                    tail: None,
                });
            }
            // addrlib's macroBlockOffset counts one slab of each smaller
            // mip after the tail block, even when the mip spans many slabs.
            let mut offset = if first_tail_mip < d.mips {
                block_bytes
            } else {
                0
            };
            for i in (0..first_tail_mip as usize).rev() {
                mips[i].offset = offset;
                offset += sizes[i];
            }
            let micro = if thick {
                let b = BLOCK_256_3D[element_log2 as usize];
                [b[0], b[1]]
            } else {
                BLOCK_256_2D[element_log2 as usize]
            };
            let (mut pitch, mut rows) = (tail_max[0], tail_max[1]);
            for i in first_tail_mip..d.mips {
                let m = max_in_tail - 1 - (i - first_tail_mip);
                let offset = if m > 6 { 16 << m } else { m << 8 };
                // Address bits 8.. of the offset, odd ones x, even ones y.
                let bits = |from: u32| (0..6).map(|b| ((offset >> (from + 2 * b)) & 1) << b).sum();
                let (mut x, mut y): (u32, u32) = (bits(9), bits(8));
                if block_log2 & 1 != 0 {
                    std::mem::swap(&mut x, &mut y);
                    if element_log2 & 1 != 0 {
                        y = (y << 1) | (x & 1);
                        x >>= 1;
                    }
                }
                let (tx, ty, tz) = (x * micro[0], y * micro[1], 0);
                let tail_offset = if thick {
                    if let Some(table) = table {
                        let axes = &table.0.axes;
                        axes[0][tx as usize] | axes[1][ty as usize] | axes[2][tz as usize]
                    } else {
                        (0..6)
                            .map(|b| (((y >> b) & 1) << (8 + 3 * b)) | (((x >> b) & 1) << (9 + 3 * b)))
                            .sum()
                    }
                } else {
                    offset
                };
                mips.push(Mip {
                    width: width(i),
                    height: height(i),
                    depth: depth_of(i),
                    pitch,
                    rows,
                    depth_pitch: if thick {
                        mip_depth(i).next_multiple_of(BLOCK_256_3D[element_log2 as usize][2])
                    } else {
                        1
                    },
                    offset: 0,
                    tail: Some(Tail {
                        offset: tail_offset,
                        x: tx,
                        y: ty,
                        z: tz,
                    }),
                });
                pitch = (pitch >> 1).max(micro[0]);
                rows = (rows >> 1).max(micro[1]);
            }
        }
        Layout {
            desc: d,
            block,
            block_log2: block.map(u32::trailing_zeros),
            thick,
            slices,
            slice_size,
            size: slice_size * u64::from(slices),
            alignment: block_bytes,
            first_tail_mip,
            mips,
            table,
        }
    }

    /// Whether [`Layout::offset`] and the copies work for this layout:
    /// linear and the modes without pipe or bank XOR, single-sampled.
    ///
    /// shortcut: no addressing for the XOR modes (`_X`, `_T`) and MSAA;
    /// they need the GPU's pipe and bank configuration (Series X and S
    /// differ). Titles use them for render targets and depth, which the
    /// host renders; add them when a title copies into or out of one.
    pub fn addressable(&self) -> bool {
        self.desc.swizzle == Swizzle::LINEAR || self.table.is_some()
    }

    /// The slice and the depth inside it for `z` (an array slice or a 3D
    /// depth slice).
    fn split(&self, z: u32) -> (u32, u32) {
        if self.thick {
            (z >> self.block_log2[2], z & (self.block[2] - 1))
        } else {
            (z, 0)
        }
    }

    /// Byte offset of element (`x`, `y`) of mip `mip` in array slice or
    /// depth slice `z`. Coordinates must lie inside the mip.
    pub fn offset(&self, mip: u32, x: u32, y: u32, z: u32) -> Result<u64, Error> {
        let m = self.mips.get(mip as usize).ok_or(Error::Invalid)?;
        let depth = if self.desc.dimension == Dimension::Tex3d {
            m.depth
        } else {
            self.slices
        };
        let inside = x < m.width && y < m.height && z < depth;
        if !inside || !self.addressable() {
            return Err(if inside {
                Error::Unsupported
            } else {
                Error::Invalid
            });
        }
        let (slice, z) = self.split(z);
        let base = u64::from(slice) * self.slice_size + m.offset;
        if self.desc.swizzle == Swizzle::LINEAR {
            let row = u64::from(y) * u64::from(m.pitch) + u64::from(x);
            return Ok(base + row * u64::from(self.desc.element_bytes));
        }
        Ok(base + self.row(m, y, z) + self.column(m, x))
    }

    /// The part of an address that depends on the row (and depth in a
    /// thick block).
    fn row(&self, m: &Mip, y: u32, z: u32) -> u64 {
        let axes = &self.table.expect("addressable tiled layout").0.axes;
        let [bw_log2, bh_log2, _] = self.block_log2;
        let log2 = self.alignment.trailing_zeros();
        // In the tail the pattern of the shifted position gives the mip's
        // offset inside the tail block.
        let y = y + m.tail.map_or(0, |t| t.y);
        let z = z + m.tail.map_or(0, |t| t.z);
        let blocks = u64::from(y >> bh_log2) * u64::from(m.pitch >> bw_log2);
        (blocks << log2) + u64::from(axes[1][(y & (self.block[1] - 1)) as usize] | axes[2][z as usize])
    }

    /// The part of an address that depends on the column.
    fn column(&self, m: &Mip, x: u32) -> u64 {
        let axes = &self.table.expect("addressable tiled layout").0.axes;
        let x = x + m.tail.map_or(0, |t| t.x);
        (u64::from(x >> self.block_log2[0]) << self.alignment.trailing_zeros())
            + u64::from(axes[0][(x & (self.block[0] - 1)) as usize])
    }

    /// Depth slices a subresource of mip `mip` covers: the mip's depth for
    /// 3D textures, else 1 (one array slice).
    pub fn subresource_depth(&self, mip: u32) -> u32 {
        self.mips.get(mip as usize).map_or(0, |m| m.depth)
    }

    /// The bytes from the texture's start that mip `first` and the smaller
    /// ones take: the smaller a mip, the nearer the start it lies, so a
    /// title that streams textures has memory for the smaller mips only and
    /// another texture right behind them. All of the layout where slices
    /// follow each other (each holds its whole chain).
    pub fn bytes_from(&self, first: u32) -> u64 {
        let whole = first == 0
            || self.slices != 1
            || self.thick
            || self.desc.dimension == Dimension::Tex3d
            || self.desc.samples != 1
            || first >= self.desc.mips;
        if whole {
            return self.size;
        }
        self.mips[first as usize..]
            .iter()
            .map(|m| match m.tail {
                Some(_) => self.alignment,
                None => m.offset + u64::from(m.pitch) * u64::from(m.rows) * u64::from(self.desc.element_bytes),
            })
            .max()
            .unwrap_or(self.size)
            .min(self.size)
    }

    /// Copies one subresource out of tiled memory (the whole texture,
    /// [`Layout::size`] bytes, or the [`Layout::bytes_from`] of the mip)
    /// into linear rows: mip `mip` of array slice
    /// `slice` (3D: every depth slice of the mip, `slice` 0). Rows are
    /// `row_pitch` bytes apart, depth slices `depth_pitch`.
    pub fn detile(
        &self,
        tiled: &[u8],
        mip: u32,
        slice: u32,
        linear: &mut [u8],
        row_pitch: usize,
        depth_pitch: usize,
    ) -> Result<(), Error> {
        self.walk::<true>(tiled, linear, mip, slice, row_pitch, depth_pitch)
    }

    /// The reverse of [`Layout::detile`]: linear rows into tiled memory.
    pub fn tile(
        &self,
        tiled: &mut [u8],
        mip: u32,
        slice: u32,
        linear: &[u8],
        row_pitch: usize,
        depth_pitch: usize,
    ) -> Result<(), Error> {
        self.walk::<false>(linear, tiled, mip, slice, row_pitch, depth_pitch)
    }

    /// Copies contiguous runs in one direction between the two layouts.
    #[allow(clippy::too_many_arguments)]
    fn walk<const DETILE: bool>(
        &self,
        src: &[u8],
        dst: &mut [u8],
        mip: u32,
        slice: u32,
        row_pitch: usize,
        depth_pitch: usize,
    ) -> Result<(), Error> {
        let m = self.mips.get(mip as usize).ok_or(Error::Invalid)?;
        let depth = m.depth;
        let first = if self.desc.dimension == Dimension::Tex3d {
            if slice != 0 {
                return Err(Error::Invalid);
            }
            0
        } else {
            slice
        };
        if first >= self.slices {
            return Err(Error::Invalid);
        }
        if !self.addressable() {
            return Err(Error::Unsupported);
        }
        let n = self.desc.element_bytes as usize;
        let bytes = m.width as usize * n;
        let slice_len = (m.height as usize - 1)
            .checked_mul(row_pitch)
            .and_then(|offset| offset.checked_add(bytes))
            .ok_or(Error::TooSmall)?;
        if row_pitch < bytes || (depth > 1 && depth_pitch < slice_len) {
            return Err(Error::TooSmall);
        }
        let need = (depth as usize - 1)
            .checked_mul(depth_pitch)
            .and_then(|offset| offset.checked_add(slice_len))
            .ok_or(Error::TooSmall)?;
        let (tiled_len, linear_len) = if DETILE {
            (src.len(), dst.len())
        } else {
            (dst.len(), src.len())
        };
        if tiled_len < self.bytes_from(mip) as usize || linear_len < need {
            return Err(Error::TooSmall);
        }
        if self.desc.swizzle == Swizzle::LINEAR {
            for z in 0..depth {
                let (s, _) = self.split(first + z);
                let base = u64::from(s) * self.slice_size + m.offset;
                for y in 0..m.height {
                    let linear_row = z as usize * depth_pitch + y as usize * row_pitch;
                    let tiled_row = (base + u64::from(y) * u64::from(m.pitch) * n as u64) as usize;
                    copy_run::<DETILE>(src, dst, tiled_row, linear_row, bytes);
                }
            }
            return Ok(());
        }

        if m.tail.is_some() {
            // Use the same coordinates as offset() for mips sharing the tail block.
            for z in 0..depth {
                let (s, inner) = self.split(first + z);
                let base = u64::from(s) * self.slice_size + m.offset;
                let linear_z = z as usize * depth_pitch;
                for y in 0..m.height {
                    let tiled_row = base + self.row(m, y, inner);
                    let linear_row = linear_z + y as usize * row_pitch;
                    for x in 0..m.width {
                        let tiled = (tiled_row + self.column(m, x)) as usize;
                        copy_run::<DETILE>(src, dst, tiled, linear_row + x as usize * n, n);
                    }
                }
            }
            return Ok(());
        }

        let table = self.table.ok_or(Error::Unsupported)?.0;
        let block_log2 = self.alignment.trailing_zeros();
        let block_bytes = self.alignment as usize;

        // Process one macro-tile at a time so each block stays hot in L1/L2
        // cache, bounds are checked once per block, and adjacent rows sharing
        // a 64-byte cache line are copied together in a single pass.
        let bw = self.block[0] as usize;
        let bh = self.block[1] as usize;
        let blocks_per_row = (m.pitch >> self.block_log2[0]) as usize;
        let tile_rows = (m.height as usize).div_ceil(bh);
        let tile_cols = (m.width as usize).div_ceil(bw);

        let total = depth as usize * m.height as usize * bytes;
        const PARALLEL_MIN_BYTES: usize = 1 << 20;
        let use_nt = {
            #[cfg(target_arch = "x86_64")]
            {
                total >= PARALLEL_MIN_BYTES && has_avx2()
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                false
            }
        };

        // One row of macro-tiles (`by`) of slice `z`, into or out of `dst`,
        // whose first byte is offset `dst_at` (linear when `DETILE`, tiled when `!DETILE`).
        let tile_row = |src: &[u8], dst: &mut [u8], dst_at: usize, z: u32, by: usize| {
            let (s, inner) = self.split(first + z);
            let base = (u64::from(s) * self.slice_size + m.offset) as usize;
            let z_off = table.axes[2][inner as usize] as usize;
            let linear_z = z as usize * depth_pitch;
            let y0 = by * bh;
            let tile_h = (m.height as usize - y0).min(bh);
            let tile_row_base = base + ((by * blocks_per_row) << block_log2);
            for bx in 0..tile_cols {
                let x0 = bx * bw;
                let tile_w = (m.width as usize - x0).min(bw);
                let block_start = tile_row_base + (bx << block_log2) - if DETILE { 0 } else { dst_at };
                let lin_base = linear_z + y0 * row_pitch + x0 * n - if DETILE { dst_at } else { 0 };
                let block = BlockCopy {
                    block_start,
                    block_bytes,
                    lin_base,
                    row_pitch,
                    elem_bytes: n,
                    z_off,
                    use_nt,
                    table,
                };
                copy_block::<DETILE>(src, dst, &block, tile_w, tile_h, block_log2);
            }
        };

        // For thick 3D `!DETILE`, invert `(z, bx) -> (bx, z)` so each 64 KiB
        // macro-tile stays resident in L1/L2 while all `z_lo..z_hi` slices write it,
        // and coalesce 4-byte `2x4x2` micro-tiles (`MICRO[2][2]`) into full 64B writes.
        let thick_4b_coalesce = !DETILE
            && self.thick
            && n == 4
            && table.strip == StripKind::SingleRow
            && table.axes[0].get(1) == Some(&4)
            && table.axes[1].get(1) == Some(&8)
            && table.axes[2].get(1) == Some(&16)
            && table.axes[1].get(2) == Some(&32);
        let tile_slab_row = |src: &[u8], dst: &mut [u8], dst_at: usize, z_lo: u32, z_hi: u32, by: usize| {
            let (s, _) = self.split(first + z_lo);
            let base = (u64::from(s) * self.slice_size + m.offset) as usize;
            let y0 = by * bh;
            let tile_h = (m.height as usize - y0).min(bh);
            let tile_row_base = base + ((by * blocks_per_row) << block_log2);
            for bx in 0..tile_cols {
                let x0 = bx * bw;
                let tile_w = (m.width as usize - x0).min(bw);
                let block_start = tile_row_base + (bx << block_log2) - dst_at;
                let mut z = z_lo;
                if thick_4b_coalesce && tile_w >= 2 && tile_h >= 4 {
                    let full_w = tile_w & !1;
                    let full_h = tile_h & !3;
                    while z < z_hi {
                        let inner = (first + z) & (self.block[2] - 1);
                        if (inner & 1) == 0 && z + 1 < z_hi {
                            let z_off = table.axes[2][inner as usize] as usize;
                            let lin_z0 = z as usize * depth_pitch + y0 * row_pitch + x0 * 4;
                            let lin_z1 = (z + 1) as usize * depth_pitch + y0 * row_pitch + x0 * 4;
                            for ly in (0..full_h).step_by(4) {
                                let yz = (table.axes[1][ly] as usize) | z_off;
                                let r00 = &src[lin_z0 + ly * row_pitch..];
                                let r01 = &src[lin_z0 + (ly + 1) * row_pitch..];
                                let r02 = &src[lin_z0 + (ly + 2) * row_pitch..];
                                let r03 = &src[lin_z0 + (ly + 3) * row_pitch..];
                                let r10 = &src[lin_z1 + ly * row_pitch..];
                                let r11 = &src[lin_z1 + (ly + 1) * row_pitch..];
                                let r12 = &src[lin_z1 + (ly + 2) * row_pitch..];
                                let r13 = &src[lin_z1 + (ly + 3) * row_pitch..];
                                for lx in (0..full_w).step_by(2) {
                                    let off = block_start + ((table.axes[0][lx] as usize) | yz);
                                    let xb = lx * 4;
                                    let mut line = [0u8; 64];
                                    line[0..8].copy_from_slice(&r00[xb..xb + 8]);
                                    line[8..16].copy_from_slice(&r01[xb..xb + 8]);
                                    line[16..24].copy_from_slice(&r10[xb..xb + 8]);
                                    line[24..32].copy_from_slice(&r11[xb..xb + 8]);
                                    line[32..40].copy_from_slice(&r02[xb..xb + 8]);
                                    line[40..48].copy_from_slice(&r03[xb..xb + 8]);
                                    line[48..56].copy_from_slice(&r12[xb..xb + 8]);
                                    line[56..64].copy_from_slice(&r13[xb..xb + 8]);
                                    dst[off..off + 64].copy_from_slice(&line);
                                }
                            }
                            if full_w < tile_w || full_h < tile_h {
                                for dz in 0..2u32 {
                                    let cz_off = table.axes[2][(inner + dz) as usize] as usize;
                                    let lin_z = (z + dz) as usize * depth_pitch + y0 * row_pitch + x0 * 4;
                                    for ly in 0..full_h {
                                        let yz = (table.axes[1][ly] as usize) | cz_off;
                                        let lin_row = lin_z + ly * row_pitch;
                                        for lx in full_w..tile_w {
                                            let off = block_start + ((table.axes[0][lx] as usize) | yz);
                                            copy_run::<false>(src, dst, off, lin_row + lx * 4, 4);
                                        }
                                    }
                                    for ly in full_h..tile_h {
                                        let yz = (table.axes[1][ly] as usize) | cz_off;
                                        let lin_row = lin_z + ly * row_pitch;
                                        for lx in 0..tile_w {
                                            let off = block_start + ((table.axes[0][lx] as usize) | yz);
                                            copy_run::<false>(src, dst, off, lin_row + lx * 4, 4);
                                        }
                                    }
                                }
                            }
                            z += 2;
                            continue;
                        }
                        let z_off = table.axes[2][inner as usize] as usize;
                        let lin_base = z as usize * depth_pitch + y0 * row_pitch + x0 * n;
                        let block = BlockCopy {
                            block_start,
                            block_bytes,
                            lin_base,
                            row_pitch,
                            elem_bytes: n,
                            z_off,
                            use_nt,
                            table,
                        };
                        copy_block::<false>(src, dst, &block, tile_w, tile_h, block_log2);
                        z += 1;
                    }
                } else {
                    while z < z_hi {
                        let inner = (first + z) & (self.block[2] - 1);
                        let z_off = table.axes[2][inner as usize] as usize;
                        let lin_base = z as usize * depth_pitch + y0 * row_pitch + x0 * n;
                        let block = BlockCopy {
                            block_start,
                            block_bytes,
                            lin_base,
                            row_pitch,
                            elem_bytes: n,
                            z_off,
                            use_nt,
                            table,
                        };
                        copy_block::<false>(src, dst, &block, tile_w, tile_h, block_log2);
                        z += 1;
                    }
                }
            }
        };

        // Multi-threaded row-band detile/tile via persistent worker pool
        // (eliminates per-texture CreateThread/DllMain loader-lock overhead).
        // For `DETILE == false`, partition by `(slab, by)` so thick 3D depth
        // slices sharing a macro-tile slab always run on the same worker.
        if depth == 0 || tile_rows == 0 {
            return Ok(());
        }
        let slab_shift = if self.thick { self.block_log2[2] } else { 0 };
        let first_slab = first >> slab_shift;
        let last_slab = (first + depth.saturating_sub(1)) >> slab_shift;
        let num_slabs = (last_slab - first_slab + 1) as usize;
        let row_bytes_tiled = blocks_per_row << block_log2;
        let last_row_bytes = tile_cols << block_log2;
        let units = if DETILE {
            depth as usize * tile_rows
        } else {
            num_slabs * tile_rows
        };
        let unit_at = |u: usize| -> usize {
            if DETILE {
                (u / tile_rows) * depth_pitch + (u % tile_rows) * bh * row_pitch
            } else {
                let s = first_slab + (u / tile_rows) as u32;
                let by = u % tile_rows;
                (u64::from(s) * self.slice_size + m.offset) as usize + by * row_bytes_tiled
            }
        };
        let run_unit = |src: &[u8], band: &mut [u8], band_start: usize, u: usize| {
            if DETILE {
                tile_row(src, band, band_start, (u / tile_rows) as u32, u % tile_rows);
            } else {
                let s = first_slab + (u / tile_rows) as u32;
                let by = u % tile_rows;
                let z_lo = (s << slab_shift).saturating_sub(first);
                let z_hi = ((s + 1) << slab_shift).saturating_sub(first).min(depth);
                if self.thick && z_hi.saturating_sub(z_lo) > 1 {
                    tile_slab_row(src, band, band_start, z_lo, z_hi, by);
                } else {
                    for z in z_lo..z_hi {
                        tile_row(src, band, band_start, z, by);
                    }
                }
            }
        };
        let wanted = if units >= 4 && total >= PARALLEL_MIN_BYTES {
            cached_parallelism()
                .min(DETILE_HELPERS + 1)
                .min((total / (256 << 10)).max(1))
                .min(units)
        } else {
            1
        };
        let mut helpers = WorkerLease::take(wanted.saturating_sub(1));
        let workers = 1 + helpers.count();
        if workers <= 1 {
            for u in 0..units {
                run_unit(src, dst, 0, u);
            }
            sfence_if_nt(use_nt);
            return Ok(());
        }
        let per_band = units.div_ceil(workers);
        let total_bands = units.div_ceil(per_band);
        let expected_helpers = total_bands.saturating_sub(1).min(helpers.count());
        let start = if DETILE { 0 } else { unit_at(0) };
        let end = if DETILE {
            need
        } else {
            unit_at(units - 1) + last_row_bytes
        };
        struct BandCtx<'a, F> {
            src: &'a [u8],
            run_unit: &'a F,
            use_nt: bool,
        }
        let ctx = BandCtx { src, run_unit: &run_unit, use_nt };
        fn run_band<F>(ctx_ptr: *const (), dst_ptr: *mut u8, dst_len: usize, band_start: usize, u0: usize, u1: usize)
        where
            F: Fn(&[u8], &mut [u8], usize, usize) + Sync,
        {
            // SAFETY: `ctx` and `dst` stay pinned on the caller's stack until
            // `BandWait::drop` observes every spawned worker completed; each
            // band's `[dst_ptr .. dst_ptr + dst_len)` slice is disjoint.
            let ctx = unsafe { &*ctx_ptr.cast::<BandCtx<'_, F>>() };
            let band = unsafe { std::slice::from_raw_parts_mut(dst_ptr, dst_len) };
            for u in u0..u1 {
                (ctx.run_unit)(ctx.src, band, band_start, u);
            }
            sfence_if_nt(ctx.use_nt);
        }
        fn make_job<F>(
            ctx: &BandCtx<'_, F>,
            band: &mut [u8],
            band_start: usize,
            u0: usize,
            u1: usize,
            state: std::sync::Arc<BandState>,
        ) -> DetileJob
        where
            F: Fn(&[u8], &mut [u8], usize, usize) + Sync,
        {
            DetileJob {
                run: run_band::<F>,
                ctx: (ctx as *const BandCtx<'_, F>).cast::<()>(),
                dst_ptr: band.as_mut_ptr(),
                dst_len: band.len(),
                band_start,
                u0,
                u1,
                state,
            }
        }
        let state = std::sync::Arc::new(BandState::new(expected_helpers));
        struct BandWait {
            expected: usize,
            state: std::sync::Arc<BandState>,
        }
        impl Drop for BandWait {
            fn drop(&mut self) {
                for _ in 0..2048 {
                    if self.state.done.load(Ordering::Acquire) >= self.expected {
                        return;
                    }
                    std::hint::spin_loop();
                }
                if self.expected < self.state.expected {
                    while self.state.done.load(Ordering::Acquire) < self.expected {
                        std::thread::yield_now();
                    }
                    return;
                }
                let mut g = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
                self.state.waiting.store(true, Ordering::SeqCst);
                while self.state.done.load(Ordering::SeqCst) < self.expected {
                    g = self.state.cv.wait(g).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
        let mut wait = BandWait { expected: 0, state: std::sync::Arc::clone(&state) };
        let mut rest = &mut dst[start..end];
        let mut at = start;
        let mut u0 = 0usize;
        let mut spawned = 0usize;
        while u0 < units {
            let u1 = (u0 + per_band).min(units);
            let band_end = if u1 < units { unit_at(u1) } else { end };
            let (band, tail) = std::mem::take(&mut rest).split_at_mut(band_end - at);
            rest = tail;
            let band_start = at;
            at = band_end;
            if u1 < units && spawned < helpers.count() {
                let worker_idx = helpers.worker_index(spawned);
                spawned += 1;
                wait.expected = spawned;
                detile_pool()[worker_idx].submit(make_job(
                    &ctx,
                    band,
                    band_start,
                    u0,
                    u1,
                    std::sync::Arc::clone(&state),
                ));
            } else {
                for u in u0..u1 {
                    run_unit(src, band, band_start, u);
                }
            }
            u0 = u1;
        }
        debug_assert_eq!(spawned, expected_helpers);
        sfence_if_nt(use_nt);
        drop(wait);
        helpers.release();
        if state.panicked.load(Ordering::Acquire) {
            panic!("texture detile worker panicked");
        }
        Ok(())
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn has_avx2() -> bool {
    static AVX2: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVX2.get_or_init(|| std::arch::is_x86_feature_detected!("avx2"))
}

#[inline(always)]
fn sfence_if_nt(use_nt: bool) {
    #[cfg(target_arch = "x86_64")]
    if use_nt {
        // SAFETY: `_mm_sfence` is baseline SSE2 on x86-64 and makes prior
        // non-temporal streaming stores globally visible before completion.
        unsafe { std::arch::x86_64::_mm_sfence() };
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = use_nt;
}

/// Process-wide budget of persistent helper threads across concurrent large detiles.
/// Initialized to 0; `detile_pool()` sets each worker's bit only after OS thread spawn succeeds.
const DETILE_HELPERS: usize = 7;
static DETILE_FREE_MASK: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

#[inline]
fn cached_parallelism() -> usize {
    static PAR: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *PAR.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

struct BandState {
    expected: usize,
    done: std::sync::atomic::AtomicUsize,
    panicked: std::sync::atomic::AtomicBool,
    waiting: std::sync::atomic::AtomicBool,
    mu: std::sync::Mutex<()>,
    cv: std::sync::Condvar,
}

impl BandState {
    fn new(expected: usize) -> Self {
        Self {
            expected,
            done: std::sync::atomic::AtomicUsize::new(0),
            panicked: std::sync::atomic::AtomicBool::new(false),
            waiting: std::sync::atomic::AtomicBool::new(false),
            mu: std::sync::Mutex::new(()),
            cv: std::sync::Condvar::new(),
        }
    }
}

struct DetileJob {
    run: fn(*const (), *mut u8, usize, usize, usize, usize),
    ctx: *const (),
    dst_ptr: *mut u8,
    dst_len: usize,
    band_start: usize,
    u0: usize,
    u1: usize,
    state: std::sync::Arc<BandState>,
}

// SAFETY: `DetileJob` points to caller-owned disjoint slices and stack context
// kept alive until `state.done` reaches `BandWait::expected`, after which the
// worker never dereferences `ctx` or `dst_ptr`.
unsafe impl Send for DetileJob {}

const WORKER_SPIN: u8 = 0;
const WORKER_PARKED: u8 = 1;
const WORKER_READY: u8 = 2;

struct DetileWorker {
    state: std::sync::atomic::AtomicU8,
    job: std::cell::UnsafeCell<Option<DetileJob>>,
    mu: std::sync::Mutex<()>,
    wake: std::sync::Condvar,
}

// SAFETY: `WorkerLease` guarantees a single submitter exclusively owns each
// worker until `BandWait::drop` observes `done >= expected`; `state`
// Acquire/Release transitions synchronize all writes and reads of `job`.
unsafe impl Sync for DetileWorker {}

impl DetileWorker {
    fn submit(&self, job: DetileJob) {
        // SAFETY: caller holds this worker's unique lease; the previous job
        // completed `state.done.fetch_add(1)` after the worker moved out `job`
        // and returned to SPIN/PARKED, so no concurrent access to `job` exists.
        unsafe { *self.job.get() = Some(job) };
        if self.state.swap(WORKER_READY, Ordering::AcqRel) == WORKER_PARKED {
            let _g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            self.wake.notify_one();
        }
    }

    fn take_job(&self) -> DetileJob {
        loop {
            for _ in 0..4096 {
                if self.state.load(Ordering::Acquire) == WORKER_READY {
                    // SAFETY: producer wrote `Some(job)` before AcqRel-swapping READY.
                    let j = unsafe { (*self.job.get()).take().expect("READY implies Some") };
                    self.state.store(WORKER_SPIN, Ordering::Release);
                    return j;
                }
                std::hint::spin_loop();
            }
            if self
                .state
                .compare_exchange(WORKER_SPIN, WORKER_PARKED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let mut g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
                while self.state.load(Ordering::Acquire) != WORKER_READY {
                    g = self.wake.wait(g).unwrap_or_else(|e| e.into_inner());
                }
                drop(g);
                // SAFETY: producer wrote `Some(job)` before AcqRel-swapping READY.
                let j = unsafe { (*self.job.get()).take().expect("READY implies Some") };
                self.state.store(WORKER_SPIN, Ordering::Release);
                return j;
            }
        }
    }
}

fn detile_pool() -> &'static [DetileWorker; DETILE_HELPERS] {
    static POOL: std::sync::OnceLock<&'static [DetileWorker; DETILE_HELPERS]> =
        std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let workers: &'static [DetileWorker; DETILE_HELPERS] = Box::leak(Box::new(std::array::from_fn(|_| {
            DetileWorker {
                state: std::sync::atomic::AtomicU8::new(WORKER_SPIN),
                job: std::cell::UnsafeCell::new(None),
                mu: std::sync::Mutex::new(()),
                wake: std::sync::Condvar::new(),
            }
        })));
        let mut ready_mask = 0u8;
        for (idx, w) in workers.iter().enumerate() {
            let spawned = std::thread::Builder::new()
                .name(format!("victory-detile-{idx}"))
                .spawn(move || loop {
                    // Lock-free spin-before-park eliminates mutex and condvar
                    // overhead across back-to-back textures in a streaming burst.
                    let job = w.take_job();
                    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        (job.run)(job.ctx, job.dst_ptr, job.dst_len, job.band_start, job.u0, job.u1);
                    }));
                    let state = job.state;
                    if res.is_err() {
                        state.panicked.store(true, Ordering::Release);
                    }
                    // `state` is Arc-owned so the worker can safely finish the
                    // Dekker wake check even if `BandWait::drop` already spun
                    // past `done >= expected` and returned. Only the last worker
                    // to finish wakes a parked caller.
                    let prev = state.done.fetch_add(1, Ordering::SeqCst);
                    if prev + 1 == state.expected && state.waiting.load(Ordering::SeqCst) {
                        let _g = state.mu.lock().unwrap_or_else(|e| e.into_inner());
                        state.cv.notify_one();
                    }
                });
            if spawned.is_ok() {
                ready_mask |= 1u8 << idx;
            }
        }
        DETILE_FREE_MASK.store(ready_mask, Ordering::Release);
        workers
    })
}

struct WorkerLease {
    mask: u8,
    indices: [usize; DETILE_HELPERS],
    count: usize,
}

impl WorkerLease {
    fn take(want: usize) -> Self {
        let mut lease = Self { mask: 0, indices: [0; DETILE_HELPERS], count: 0 };
        if want == 0 {
            return lease;
        }
        let _ = detile_pool();
        let want = want.min(DETILE_HELPERS);
        let mut avail = DETILE_FREE_MASK.load(Ordering::Relaxed);
        loop {
            if avail == 0 {
                return lease;
            }
            let mut take_mask = 0u8;
            let mut rem = avail;
            let mut count = 0usize;
            let mut indices = [0usize; DETILE_HELPERS];
            while rem != 0 && count < want {
                let bit = rem.trailing_zeros() as usize;
                take_mask |= 1u8 << bit;
                indices[count] = bit;
                count += 1;
                rem &= rem - 1;
            }
            match DETILE_FREE_MASK.compare_exchange_weak(
                avail,
                avail & !take_mask,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    lease.mask = take_mask;
                    lease.indices = indices;
                    lease.count = count;
                    return lease;
                }
                Err(seen) => avail = seen,
            }
        }
    }

    #[inline]
    fn count(&self) -> usize {
        self.count
    }

    #[inline]
    fn worker_index(&self, i: usize) -> usize {
        self.indices[i]
    }

    fn release(&mut self) {
        if self.mask != 0 {
            DETILE_FREE_MASK.fetch_or(self.mask, Ordering::Release);
            self.mask = 0;
            self.count = 0;
        }
    }
}

impl Drop for WorkerLease {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
struct Helpers<'a>(usize, &'a AtomicUsize);

#[cfg(test)]
impl<'a> Helpers<'a> {
    fn take(busy: &'a AtomicUsize, want: usize) -> Self {
        if want == 0 {
            return Helpers(0, busy);
        }
        let mut now = busy.load(Ordering::Relaxed);
        loop {
            let n = want.min(DETILE_HELPERS.saturating_sub(now));
            if n == 0 {
                return Helpers(0, busy);
            }
            match busy.compare_exchange_weak(now, now + n, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return Helpers(n, busy),
                Err(seen) => now = seen,
            }
        }
    }
}

#[cfg(test)]
impl Drop for Helpers<'_> {
    fn drop(&mut self) {
        if self.0 > 0 {
            self.1.fetch_sub(self.0, Ordering::AcqRel);
        }
    }
}

struct BlockCopy<'a> {
    block_start: usize,
    block_bytes: usize,
    lin_base: usize,
    row_pitch: usize,
    elem_bytes: usize,
    z_off: usize,
    use_nt: bool,
    table: &'a SwizzleTable,
}

fn copy_run<const DETILE: bool>(
    src: &[u8],
    dst: &mut [u8],
    tiled: usize,
    linear: usize,
    len: usize,
) {
    let (from, to) = if DETILE {
        (tiled, linear)
    } else {
        (linear, tiled)
    };
    dst[to..][..len].copy_from_slice(&src[from..][..len]);
}

fn copy_block<const DETILE: bool>(
    src: &[u8],
    dst: &mut [u8],
    block: &BlockCopy<'_>,
    tile_w: usize,
    tile_h: usize,
    block_log2: u32,
) {
    let table = block.table;
    let full_cols = tile_w / table.run_elems;
    let rem_start = full_cols * table.run_elems;
    let mut ly = 0usize;

    if full_cols > 0 {
        let col_strips = &table.col_strips[..full_cols.min(table.col_strips.len())];
        let strip_ok = !col_strips.is_empty()
            && match table.strip {
                StripKind::Rows4x16 | StripKind::Rows2x32 => block.z_off.is_multiple_of(64),
                StripKind::Rows2x16 => block.z_off.is_multiple_of(32),
                StripKind::SingleRow => false,
            };
        if strip_ok {
            ly = match block_log2 {
                16 => copy_strips::<1024, 2048, DETILE>(src, dst, block, tile_h, col_strips),
                12 => copy_strips::<64, 128, DETILE>(src, dst, block, tile_h, col_strips),
                8 => copy_strips::<4, 8, DETILE>(src, dst, block, tile_h, col_strips),
                _ => 0,
            };
        }

        // Remaining rows (bottom edge or SingleRow patterns) in `run_bytes` chunks.
        let col_runs = &table.col_runs[..full_cols];
        let row_bytes = full_cols * table.run_bytes;
        while ly < tile_h {
            let yz = (table.axes[1][ly] as usize) | block.z_off;
            let lin_row = block.lin_base + ly * block.row_pitch;
            match table.run_bytes {
                32 => copy_row_runs::<32, DETILE>(
                    src,
                    dst,
                    block,
                    col_runs,
                    yz >> 5,
                    lin_row,
                    row_bytes,
                ),
                16 => copy_row_runs::<16, DETILE>(
                    src,
                    dst,
                    block,
                    col_runs,
                    yz >> 4,
                    lin_row,
                    row_bytes,
                ),
                8 => copy_row_runs::<8, DETILE>(
                    src,
                    dst,
                    block,
                    col_runs,
                    yz >> 3,
                    lin_row,
                    row_bytes,
                ),
                4 => copy_row_runs::<4, DETILE>(
                    src,
                    dst,
                    block,
                    col_runs,
                    yz >> 2,
                    lin_row,
                    row_bytes,
                ),
                _ => {
                    for x in 0..rem_start {
                        let off = block.block_start + ((table.axes[0][x] as usize) | yz);
                        copy_run::<DETILE>(
                            src,
                            dst,
                            off,
                            lin_row + x * block.elem_bytes,
                            block.elem_bytes,
                        );
                    }
                }
            }
            ly += 1;
        }
    }

    // Trailing partial-run elements on the rightmost column of an unaligned width.
    if rem_start < tile_w {
        for y in 0..tile_h {
            let yz = (table.axes[1][y] as usize) | block.z_off;
            let lin_row = block.lin_base + y * block.row_pitch;
            for x in rem_start..tile_w {
                let off = block.block_start + ((table.axes[0][x] as usize) | yz);
                copy_run::<DETILE>(
                    src,
                    dst,
                    off,
                    lin_row + x * block.elem_bytes,
                    block.elem_bytes,
                );
            }
        }
    }
}

fn copy_strips<const LINES64: usize, const CHUNKS32: usize, const DETILE: bool>(
    src: &[u8],
    dst: &mut [u8],
    block: &BlockCopy<'_>,
    tile_h: usize,
    col_strips: &[u16],
) -> usize {
    let table = block.table;
    let block_end = block.block_start + block.block_bytes;
    let mut ly = 0;
    match table.strip {
        StripKind::Rows4x16 => {
            let end = tile_h & !3;
            if DETILE {
                let tile64 = src[block.block_start..block_end].as_chunks::<64>().0;
                while ly < end {
                    let y_line = ((table.axes[1][ly] as usize) | block.z_off) >> 6;
                    detile_strip_4x16::<LINES64>(
                        tile64,
                        col_strips,
                        y_line,
                        &mut dst[block.lin_base + ly * block.row_pitch..],
                        block.row_pitch,
                        block.use_nt,
                    );
                    ly += 4;
                }
            } else {
                let tile64 = dst[block.block_start..block_end].as_chunks_mut::<64>().0;
                while ly < end {
                    let y_line = ((table.axes[1][ly] as usize) | block.z_off) >> 6;
                    tile_strip_4x16::<LINES64>(
                        tile64,
                        col_strips,
                        y_line,
                        &src[block.lin_base + ly * block.row_pitch..],
                        block.row_pitch,
                        block.use_nt,
                    );
                    ly += 4;
                }
            }
        }
        StripKind::Rows2x32 => {
            let end = tile_h & !1;
            if DETILE {
                let tile64 = src[block.block_start..block_end].as_chunks::<64>().0;
                while ly < end {
                    let y_line = ((table.axes[1][ly] as usize) | block.z_off) >> 6;
                    detile_strip_2::<64, 32, LINES64>(
                        tile64,
                        col_strips,
                        y_line,
                        &mut dst[block.lin_base + ly * block.row_pitch..],
                        block.row_pitch,
                        block.use_nt,
                    );
                    ly += 2;
                }
            } else {
                let tile64 = dst[block.block_start..block_end].as_chunks_mut::<64>().0;
                while ly < end {
                    let y_line = ((table.axes[1][ly] as usize) | block.z_off) >> 6;
                    tile_strip_2::<64, 32, LINES64>(
                        tile64,
                        col_strips,
                        y_line,
                        &src[block.lin_base + ly * block.row_pitch..],
                        block.row_pitch,
                        block.use_nt,
                    );
                    ly += 2;
                }
            }
        }
        StripKind::Rows2x16 => {
            let end = tile_h & !1;
            if DETILE {
                let tile32 = src[block.block_start..block_end].as_chunks::<32>().0;
                while ly < end {
                    let y_chunk = ((table.axes[1][ly] as usize) | block.z_off) >> 5;
                    detile_strip_2::<32, 16, CHUNKS32>(
                        tile32,
                        col_strips,
                        y_chunk,
                        &mut dst[block.lin_base + ly * block.row_pitch..],
                        block.row_pitch,
                        block.use_nt,
                    );
                    ly += 2;
                }
            } else {
                let tile32 = dst[block.block_start..block_end].as_chunks_mut::<32>().0;
                while ly < end {
                    let y_chunk = ((table.axes[1][ly] as usize) | block.z_off) >> 5;
                    tile_strip_2::<32, 16, CHUNKS32>(
                        tile32,
                        col_strips,
                        y_chunk,
                        &src[block.lin_base + ly * block.row_pitch..],
                        block.row_pitch,
                        block.use_nt,
                    );
                    ly += 2;
                }
            }
        }
        StripKind::SingleRow => {}
    }
    ly
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn detile_strip_4x16_avx2<const BLOCK_LINES: usize, const NT: bool>(
    tile64: &[[u8; 64]],
    col_strips: &[u16],
    y_line: usize,
    dst: &mut [u8],
    row_pitch: usize,
) -> usize {
    use std::arch::x86_64::*;
    let mask = BLOCK_LINES - 1;
    let n = col_strips.len();
    let base = tile64.as_ptr().cast::<u8>();
    let mut d0 = dst.as_mut_ptr();
    let mut d1 = d0.wrapping_add(row_pitch);
    let mut d2 = d1.wrapping_add(row_pitch);
    let mut d3 = d2.wrapping_add(row_pitch);
    let mut i = 0;
    while i + 4 <= n {
        if i + 8 <= n {
            // SAFETY: `mask == BLOCK_LINES - 1` keeps every offset inside `tile64`.
            unsafe {
                let pf0 = ((y_line | usize::from(col_strips[i + 4])) & mask) * 64;
                let pf1 = ((y_line | usize::from(col_strips[i + 5])) & mask) * 64;
                let pf2 = ((y_line | usize::from(col_strips[i + 6])) & mask) * 64;
                let pf3 = ((y_line | usize::from(col_strips[i + 7])) & mask) * 64;
                _mm_prefetch::<_MM_HINT_T0>(base.add(pf0).cast::<i8>());
                _mm_prefetch::<_MM_HINT_T0>(base.add(pf1).cast::<i8>());
                _mm_prefetch::<_MM_HINT_T0>(base.add(pf2).cast::<i8>());
                _mm_prefetch::<_MM_HINT_T0>(base.add(pf3).cast::<i8>());
            }
        }
        let o0 = ((y_line | usize::from(col_strips[i])) & mask) * 64;
        let o1 = ((y_line | usize::from(col_strips[i + 1])) & mask) * 64;
        let o2 = ((y_line | usize::from(col_strips[i + 2])) & mask) * 64;
        let o3 = ((y_line | usize::from(col_strips[i + 3])) & mask) * 64;
        // SAFETY: caller asserted `tile64.len() == BLOCK_LINES`, `dst` holds
        // 4 disjoint rows of `n * 16` bytes at stride `row_pitch`, and when
        // `NT` is true `dst.as_ptr()` and `row_pitch` are 32-byte aligned.
        unsafe {
            let a0 = _mm256_loadu_si256(base.add(o0).cast());
            let a1 = _mm256_loadu_si256(base.add(o0 + 32).cast());
            let b0 = _mm256_loadu_si256(base.add(o1).cast());
            let b1 = _mm256_loadu_si256(base.add(o1 + 32).cast());
            let c0 = _mm256_loadu_si256(base.add(o2).cast());
            let c1 = _mm256_loadu_si256(base.add(o2 + 32).cast());
            let e0 = _mm256_loadu_si256(base.add(o3).cast());
            let e1 = _mm256_loadu_si256(base.add(o3 + 32).cast());

            let r0_lo = _mm256_permute2x128_si256::<0x20>(a0, b0);
            let r0_hi = _mm256_permute2x128_si256::<0x20>(c0, e0);
            let r1_lo = _mm256_permute2x128_si256::<0x31>(a0, b0);
            let r1_hi = _mm256_permute2x128_si256::<0x31>(c0, e0);
            let r2_lo = _mm256_permute2x128_si256::<0x20>(a1, b1);
            let r2_hi = _mm256_permute2x128_si256::<0x20>(c1, e1);
            let r3_lo = _mm256_permute2x128_si256::<0x31>(a1, b1);
            let r3_hi = _mm256_permute2x128_si256::<0x31>(c1, e1);

            if NT {
                _mm256_stream_si256(d0.cast(), r0_lo);
                _mm256_stream_si256(d0.add(32).cast(), r0_hi);
                _mm256_stream_si256(d1.cast(), r1_lo);
                _mm256_stream_si256(d1.add(32).cast(), r1_hi);
                _mm256_stream_si256(d2.cast(), r2_lo);
                _mm256_stream_si256(d2.add(32).cast(), r2_hi);
                _mm256_stream_si256(d3.cast(), r3_lo);
                _mm256_stream_si256(d3.add(32).cast(), r3_hi);
            } else {
                _mm256_storeu_si256(d0.cast(), r0_lo);
                _mm256_storeu_si256(d0.add(32).cast(), r0_hi);
                _mm256_storeu_si256(d1.cast(), r1_lo);
                _mm256_storeu_si256(d1.add(32).cast(), r1_hi);
                _mm256_storeu_si256(d2.cast(), r2_lo);
                _mm256_storeu_si256(d2.add(32).cast(), r2_hi);
                _mm256_storeu_si256(d3.cast(), r3_lo);
                _mm256_storeu_si256(d3.add(32).cast(), r3_hi);
            }
            d0 = d0.add(64);
            d1 = d1.add(64);
            d2 = d2.add(64);
            d3 = d3.add(64);
        }
        i += 4;
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn tile_strip_4x16_avx2<const BLOCK_LINES: usize, const NT: bool>(
    tile64: &mut [[u8; 64]],
    col_strips: &[u16],
    y_line: usize,
    src: &[u8],
    row_pitch: usize,
) -> usize {
    use std::arch::x86_64::*;
    let mask = BLOCK_LINES - 1;
    let n = col_strips.len();
    let base = tile64.as_mut_ptr().cast::<u8>();
    let mut s0 = src.as_ptr();
    let mut s1 = s0.wrapping_add(row_pitch);
    let mut s2 = s1.wrapping_add(row_pitch);
    let mut s3 = s2.wrapping_add(row_pitch);
    let mut i = 0;
    while i + 4 <= n {
        let o0 = ((y_line | usize::from(col_strips[i])) & mask) * 64;
        let o1 = ((y_line | usize::from(col_strips[i + 1])) & mask) * 64;
        let o2 = ((y_line | usize::from(col_strips[i + 2])) & mask) * 64;
        let o3 = ((y_line | usize::from(col_strips[i + 3])) & mask) * 64;
        // SAFETY: caller asserted `tile64.len() == BLOCK_LINES`, `src` holds
        // 4 rows of `n * 16` bytes at stride `row_pitch`, and when `NT` is true
        // `tile64.as_ptr()` is 32-byte aligned (so every `base + o*` and `+32` is too).
        unsafe {
            let r0_lo = _mm256_loadu_si256(s0.cast());
            let r0_hi = _mm256_loadu_si256(s0.add(32).cast());
            let r1_lo = _mm256_loadu_si256(s1.cast());
            let r1_hi = _mm256_loadu_si256(s1.add(32).cast());
            let r2_lo = _mm256_loadu_si256(s2.cast());
            let r2_hi = _mm256_loadu_si256(s2.add(32).cast());
            let r3_lo = _mm256_loadu_si256(s3.cast());
            let r3_hi = _mm256_loadu_si256(s3.add(32).cast());

            let a0 = _mm256_permute2x128_si256::<0x20>(r0_lo, r1_lo);
            let a1 = _mm256_permute2x128_si256::<0x20>(r2_lo, r3_lo);
            let b0 = _mm256_permute2x128_si256::<0x31>(r0_lo, r1_lo);
            let b1 = _mm256_permute2x128_si256::<0x31>(r2_lo, r3_lo);
            let c0 = _mm256_permute2x128_si256::<0x20>(r0_hi, r1_hi);
            let c1 = _mm256_permute2x128_si256::<0x20>(r2_hi, r3_hi);
            let e0 = _mm256_permute2x128_si256::<0x31>(r0_hi, r1_hi);
            let e1 = _mm256_permute2x128_si256::<0x31>(r2_hi, r3_hi);

            if NT {
                _mm256_stream_si256(base.add(o0).cast(), a0);
                _mm256_stream_si256(base.add(o0 + 32).cast(), a1);
                _mm256_stream_si256(base.add(o1).cast(), b0);
                _mm256_stream_si256(base.add(o1 + 32).cast(), b1);
                _mm256_stream_si256(base.add(o2).cast(), c0);
                _mm256_stream_si256(base.add(o2 + 32).cast(), c1);
                _mm256_stream_si256(base.add(o3).cast(), e0);
                _mm256_stream_si256(base.add(o3 + 32).cast(), e1);
            } else {
                _mm256_storeu_si256(base.add(o0).cast(), a0);
                _mm256_storeu_si256(base.add(o0 + 32).cast(), a1);
                _mm256_storeu_si256(base.add(o1).cast(), b0);
                _mm256_storeu_si256(base.add(o1 + 32).cast(), b1);
                _mm256_storeu_si256(base.add(o2).cast(), c0);
                _mm256_storeu_si256(base.add(o2 + 32).cast(), c1);
                _mm256_storeu_si256(base.add(o3).cast(), e0);
                _mm256_storeu_si256(base.add(o3 + 32).cast(), e1);
            }
            s0 = s0.add(64);
            s1 = s1.add(64);
            s2 = s2.add(64);
            s3 = s3.add(64);
        }
        i += 4;
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn detile_strip_2_32_avx2<const BLOCK_CHUNKS: usize, const NT: bool>(
    tile: &[[u8; 64]],
    col_strips: &[u16],
    y_chunk: usize,
    dst: &mut [u8],
    row_pitch: usize,
) {
    use std::arch::x86_64::*;
    let mask = BLOCK_CHUNKS - 1;
    let n = col_strips.len();
    let base = tile.as_ptr().cast::<u8>();
    let mut d0 = dst.as_mut_ptr();
    let mut d1 = d0.wrapping_add(row_pitch);
    for i in 0..n {
        if i + 8 < n {
            // SAFETY: `mask == BLOCK_CHUNKS - 1` keeps offset within `tile`.
            unsafe {
                let pf = ((y_chunk | usize::from(col_strips[i + 8])) & mask) * 64;
                _mm_prefetch::<_MM_HINT_T0>(base.add(pf).cast::<i8>());
            }
        }
        let o = ((y_chunk | usize::from(col_strips[i])) & mask) * 64;
        // SAFETY: caller asserted `tile.len() == BLOCK_CHUNKS`, `dst` holds 2 rows
        // of `n * 32` bytes at stride `row_pitch`, and `NT` implies 32B alignment.
        unsafe {
            let v0 = _mm256_loadu_si256(base.add(o).cast());
            let v1 = _mm256_loadu_si256(base.add(o + 32).cast());
            if NT {
                _mm256_stream_si256(d0.cast(), v0);
                _mm256_stream_si256(d1.cast(), v1);
            } else {
                _mm256_storeu_si256(d0.cast(), v0);
                _mm256_storeu_si256(d1.cast(), v1);
            }
            d0 = d0.add(32);
            d1 = d1.add(32);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn tile_strip_2_32_avx2<const BLOCK_CHUNKS: usize, const NT: bool>(
    tile: &mut [[u8; 64]],
    col_strips: &[u16],
    y_chunk: usize,
    src: &[u8],
    row_pitch: usize,
) {
    use std::arch::x86_64::*;
    let mask = BLOCK_CHUNKS - 1;
    let base = tile.as_mut_ptr().cast::<u8>();
    let mut s0 = src.as_ptr();
    let mut s1 = s0.wrapping_add(row_pitch);
    for &col in col_strips {
        let o = ((y_chunk | usize::from(col)) & mask) * 64;
        // SAFETY: caller asserted `tile.len() == BLOCK_CHUNKS`, `src` holds 2 rows
        // of `n * 32` bytes at stride `row_pitch`, and `NT` implies 32B alignment.
        unsafe {
            let v0 = _mm256_loadu_si256(s0.cast());
            let v1 = _mm256_loadu_si256(s1.cast());
            if NT {
                _mm256_stream_si256(base.add(o).cast(), v0);
                _mm256_stream_si256(base.add(o + 32).cast(), v1);
            } else {
                _mm256_storeu_si256(base.add(o).cast(), v0);
                _mm256_storeu_si256(base.add(o + 32).cast(), v1);
            }
            s0 = s0.add(32);
            s1 = s1.add(32);
        }
    }
}

#[inline(always)]
fn detile_strip_4x16<const BLOCK_LINES: usize>(
    tile64: &[[u8; 64]],
    col_strips: &[u16],
    y_line: usize,
    dst: &mut [u8],
    row_pitch: usize,
    use_nt: bool,
) {
    let mask = BLOCK_LINES - 1;
    let n = col_strips.len();
    let strip_bytes = n * 16;
    assert!(tile64.len() == BLOCK_LINES);
    assert!(row_pitch >= strip_bytes && dst.len() >= 3 * row_pitch + strip_bytes);
    let mut i = 0;
    #[cfg(target_arch = "x86_64")]
    if n >= 4 && has_avx2() {
        let nt_ok = use_nt && (((dst.as_ptr() as usize) | row_pitch) & 31) == 0;
        // SAFETY: AVX2 detected, slice bounds asserted above, and `nt_ok` checks 32B alignment.
        i = unsafe {
            if nt_ok {
                detile_strip_4x16_avx2::<BLOCK_LINES, true>(tile64, col_strips, y_line, dst, row_pitch)
            } else {
                detile_strip_4x16_avx2::<BLOCK_LINES, false>(tile64, col_strips, y_line, dst, row_pitch)
            }
        };
        if i == n {
            return;
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = use_nt;
    let (row0, rest) = dst.split_at_mut(row_pitch);
    let (row1, rest) = rest.split_at_mut(row_pitch);
    let (row2, row3) = rest.split_at_mut(row_pitch);
    let d0 = row0[..strip_bytes].as_chunks_mut::<16>().0;
    let d1 = row1[..strip_bytes].as_chunks_mut::<16>().0;
    let d2 = row2[..strip_bytes].as_chunks_mut::<16>().0;
    let d3 = row3[..strip_bytes].as_chunks_mut::<16>().0;
    assert!(d0.len() == n && d1.len() == n && d2.len() == n && d3.len() == n);
    // Unroll 4 columns at a time so each destination row receives a full
    // contiguous 64-byte cache line per iteration, avoiding 4-way RFO thrash.
    while i + 4 <= n {
        #[cfg(target_arch = "x86_64")]
        if i + 8 <= n {
            let pf0 = (y_line | usize::from(col_strips[i + 4])) & mask;
            let pf1 = (y_line | usize::from(col_strips[i + 5])) & mask;
            let pf2 = (y_line | usize::from(col_strips[i + 6])) & mask;
            let pf3 = (y_line | usize::from(col_strips[i + 7])) & mask;
            // SAFETY: every `pf* < tile64.len()` because `mask == BLOCK_LINES - 1`.
            unsafe {
                let base = tile64.as_ptr();
                std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(base.add(pf0).cast::<i8>());
                std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(base.add(pf1).cast::<i8>());
                std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(base.add(pf2).cast::<i8>());
                std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(base.add(pf3).cast::<i8>());
            }
        }
        let idx0 = y_line | usize::from(col_strips[i]);
        let idx1 = y_line | usize::from(col_strips[i + 1]);
        let idx2 = y_line | usize::from(col_strips[i + 2]);
        let idx3 = y_line | usize::from(col_strips[i + 3]);
        debug_assert!(idx0 < BLOCK_LINES && idx1 < BLOCK_LINES && idx2 < BLOCK_LINES && idx3 < BLOCK_LINES);
        let c0 = tile64[idx0 & mask].as_chunks::<16>().0;
        let c1 = tile64[idx1 & mask].as_chunks::<16>().0;
        let c2 = tile64[idx2 & mask].as_chunks::<16>().0;
        let c3 = tile64[idx3 & mask].as_chunks::<16>().0;
        d0[i] = c0[0];
        d0[i + 1] = c1[0];
        d0[i + 2] = c2[0];
        d0[i + 3] = c3[0];
        d1[i] = c0[1];
        d1[i + 1] = c1[1];
        d1[i + 2] = c2[1];
        d1[i + 3] = c3[1];
        d2[i] = c0[2];
        d2[i + 1] = c1[2];
        d2[i + 2] = c2[2];
        d2[i + 3] = c3[2];
        d3[i] = c0[3];
        d3[i + 1] = c1[3];
        d3[i + 2] = c2[3];
        d3[i + 3] = c3[3];
        i += 4;
    }
    while i < n {
        let idx = y_line | usize::from(col_strips[i]);
        debug_assert!(idx < BLOCK_LINES);
        let chunks = tile64[idx & mask].as_chunks::<16>().0;
        d0[i] = chunks[0];
        d1[i] = chunks[1];
        d2[i] = chunks[2];
        d3[i] = chunks[3];
        i += 1;
    }
}

#[inline(always)]
fn tile_strip_4x16<const BLOCK_LINES: usize>(
    tile64: &mut [[u8; 64]],
    col_strips: &[u16],
    y_line: usize,
    src: &[u8],
    row_pitch: usize,
    use_nt: bool,
) {
    let mask = BLOCK_LINES - 1;
    let n = col_strips.len();
    let strip_bytes = n * 16;
    assert!(tile64.len() == BLOCK_LINES);
    assert!(row_pitch >= strip_bytes && src.len() >= 3 * row_pitch + strip_bytes);
    let mut i = 0;
    #[cfg(target_arch = "x86_64")]
    if n >= 4 && has_avx2() {
        let nt_ok = use_nt && ((tile64.as_ptr() as usize) & 31) == 0;
        // SAFETY: AVX2 detected, slice bounds asserted above, and `nt_ok` checks 32B alignment.
        i = unsafe {
            if nt_ok {
                tile_strip_4x16_avx2::<BLOCK_LINES, true>(tile64, col_strips, y_line, src, row_pitch)
            } else {
                tile_strip_4x16_avx2::<BLOCK_LINES, false>(tile64, col_strips, y_line, src, row_pitch)
            }
        };
        if i == n {
            return;
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = use_nt;
    let s0 = src[..strip_bytes].as_chunks::<16>().0;
    let s1 = src[row_pitch..][..strip_bytes].as_chunks::<16>().0;
    let s2 = src[2 * row_pitch..][..strip_bytes].as_chunks::<16>().0;
    let s3 = src[3 * row_pitch..][..strip_bytes].as_chunks::<16>().0;
    assert!(s0.len() == n && s1.len() == n && s2.len() == n && s3.len() == n);
    while i < n {
        let idx = y_line | usize::from(col_strips[i]);
        debug_assert!(idx < BLOCK_LINES);
        let chunks = tile64[idx & mask].as_chunks_mut::<16>().0;
        chunks[0] = s0[i];
        chunks[1] = s1[i];
        chunks[2] = s2[i];
        chunks[3] = s3[i];
        i += 1;
    }
}

#[inline(always)]
fn detile_strip_2<const STRIP: usize, const RUN: usize, const BLOCK_CHUNKS: usize>(
    tile: &[[u8; STRIP]],
    col_strips: &[u16],
    y_chunk: usize,
    dst: &mut [u8],
    row_pitch: usize,
    use_nt: bool,
) {
    let mask = BLOCK_CHUNKS - 1;
    let n = col_strips.len();
    let strip_bytes = n * RUN;
    assert!(tile.len() == BLOCK_CHUNKS && row_pitch >= strip_bytes && dst.len() >= row_pitch + strip_bytes);
    #[cfg(target_arch = "x86_64")]
    if STRIP == 64 && RUN == 32 && has_avx2() {
        // SAFETY: `STRIP == 64` guarantees `[u8; STRIP]` has identical layout to `[u8; 64]`.
        let tile64 = unsafe { std::slice::from_raw_parts(tile.as_ptr().cast::<[u8; 64]>(), tile.len()) };
        let nt_ok = use_nt && (((dst.as_ptr() as usize) | row_pitch) & 31) == 0;
        // SAFETY: AVX2 detected, bounds asserted above, and `nt_ok` checks 32B alignment.
        unsafe {
            if nt_ok {
                detile_strip_2_32_avx2::<BLOCK_CHUNKS, true>(tile64, col_strips, y_chunk, dst, row_pitch);
            } else {
                detile_strip_2_32_avx2::<BLOCK_CHUNKS, false>(tile64, col_strips, y_chunk, dst, row_pitch);
            }
        }
        return;
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = use_nt;
    let (row0, row1) = dst.split_at_mut(row_pitch);
    let d0 = row0[..strip_bytes].as_chunks_mut::<RUN>().0;
    let d1 = row1[..strip_bytes].as_chunks_mut::<RUN>().0;
    assert!(d0.len() == n && d1.len() == n);
    let mut i = 0;
    while i + 2 <= n {
        #[cfg(target_arch = "x86_64")]
        if i + 10 <= n {
            let pf0 = (y_chunk | usize::from(col_strips[i + 8])) & mask;
            let pf1 = (y_chunk | usize::from(col_strips[i + 9])) & mask;
            // SAFETY: `pf0`/`pf1 < tile.len()` because `mask == BLOCK_CHUNKS - 1`.
            unsafe {
                let base = tile.as_ptr();
                std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(base.add(pf0).cast::<i8>());
                std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(base.add(pf1).cast::<i8>());
            }
        }
        let idx0 = y_chunk | usize::from(col_strips[i]);
        let idx1 = y_chunk | usize::from(col_strips[i + 1]);
        debug_assert!(idx0 < BLOCK_CHUNKS && idx1 < BLOCK_CHUNKS);
        let c0 = tile[idx0 & mask].as_chunks::<RUN>().0;
        let c1 = tile[idx1 & mask].as_chunks::<RUN>().0;
        d0[i] = c0[0];
        d0[i + 1] = c1[0];
        d1[i] = c0[1];
        d1[i + 1] = c1[1];
        i += 2;
    }
    while i < n {
        let idx = y_chunk | usize::from(col_strips[i]);
        debug_assert!(idx < BLOCK_CHUNKS);
        let chunks = tile[idx & mask].as_chunks::<RUN>().0;
        d0[i] = chunks[0];
        d1[i] = chunks[1];
        i += 1;
    }
}

#[inline(always)]
fn tile_strip_2<const STRIP: usize, const RUN: usize, const BLOCK_CHUNKS: usize>(
    tile: &mut [[u8; STRIP]],
    col_strips: &[u16],
    y_chunk: usize,
    src: &[u8],
    row_pitch: usize,
    use_nt: bool,
) {
    let mask = BLOCK_CHUNKS - 1;
    let n = col_strips.len();
    let strip_bytes = n * RUN;
    assert!(tile.len() == BLOCK_CHUNKS && row_pitch >= strip_bytes && src.len() >= row_pitch + strip_bytes);
    #[cfg(target_arch = "x86_64")]
    if STRIP == 64 && RUN == 32 && has_avx2() {
        // SAFETY: `STRIP == 64` guarantees `[u8; STRIP]` has identical layout to `[u8; 64]`.
        let tile64 = unsafe { std::slice::from_raw_parts_mut(tile.as_mut_ptr().cast::<[u8; 64]>(), tile.len()) };
        let nt_ok = use_nt && ((tile64.as_ptr() as usize) & 31) == 0;
        // SAFETY: AVX2 detected, bounds asserted above, and `nt_ok` checks 32B alignment.
        unsafe {
            if nt_ok {
                tile_strip_2_32_avx2::<BLOCK_CHUNKS, true>(tile64, col_strips, y_chunk, src, row_pitch);
            } else {
                tile_strip_2_32_avx2::<BLOCK_CHUNKS, false>(tile64, col_strips, y_chunk, src, row_pitch);
            }
        }
        return;
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = use_nt;
    let s0 = src[..strip_bytes].as_chunks::<RUN>().0;
    let s1 = src[row_pitch..][..strip_bytes].as_chunks::<RUN>().0;
    assert!(s0.len() == n && s1.len() == n);
    let mut i = 0;
    while i < n {
        let idx = y_chunk | usize::from(col_strips[i]);
        debug_assert!(idx < BLOCK_CHUNKS);
        let chunks = tile[idx & mask].as_chunks_mut::<RUN>().0;
        chunks[0] = s0[i];
        chunks[1] = s1[i];
        i += 1;
    }
}

#[inline]
fn copy_row_runs<const N: usize, const DETILE: bool>(
    src: &[u8],
    dst: &mut [u8],
    block: &BlockCopy<'_>,
    col_runs: &[u16],
    yz_run: usize,
    lin_row: usize,
    row_bytes: usize,
) {
    let block_end = block.block_start + block.block_bytes;
    if DETILE {
        let tiled = src[block.block_start..block_end].as_chunks::<N>().0;
        let mask = tiled.len() - 1;
        let linear = dst[lin_row..][..row_bytes].as_chunks_mut::<N>().0;
        for (out, &col) in linear.iter_mut().zip(col_runs) {
            let idx = yz_run | usize::from(col);
            debug_assert!(idx < tiled.len());
            *out = tiled[idx & mask];
        }
    } else {
        let tiled = dst[block.block_start..block_end].as_chunks_mut::<N>().0;
        let mask = tiled.len() - 1;
        let linear = src[lin_row..][..row_bytes].as_chunks::<N>().0;
        for (input, &col) in linear.iter().zip(col_runs) {
            let idx = yz_run | usize::from(col);
            debug_assert!(idx < tiled.len());
            tiled[idx & mask] = *input;
        }
    }
}

/// What a DXGI format stores per element: bytes, texels per element side
/// (4 for block compression), and whether its stencil is a second plane
/// (the GPU keeps depth and stencil apart).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub bytes: u32,
    pub block: u32,
    pub stencil: bool,
}

/// By DXGI format number. `None` for 96-bit, 1-bit, packed 4:2:2 and video
/// formats.
///
/// shortcut: those formats have no layout here; add them when a title uses
/// one.
pub fn format(dxgi: u32) -> Option<Format> {
    let (bytes, block, stencil) = match dxgi {
        1..=4 => (16, 1, false),
        9..=18 => (8, 1, false),
        19..=22 | 44..=47 => (4, 1, true),
        23..=43 | 67 | 87..=93 | 116 | 117 => (4, 1, false),
        48..=59 | 85 | 86 | 115 => (2, 1, false),
        118..=120 => (2, 1, true),
        60..=65 => (1, 1, false),
        70..=72 | 79..=81 => (8, 4, false),
        73..=78 | 82..=84 | 94..=99 => (16, 4, false),
        _ => return None,
    };
    Some(Format {
        bytes,
        block,
        stencil,
    })
}

/// A texture as the console allocates it: a D3D12-style description with
/// a swizzle mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureDesc {
    pub dimension: Dimension,
    /// In texels.
    pub width: u32,
    pub height: u32,
    /// Depth of a 3D texture, else the array size.
    pub depth_or_array: u32,
    /// 0: the full chain.
    pub mips: u32,
    /// DXGI format number.
    pub format: u32,
    pub samples: u32,
    pub swizzle: Swizzle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plane {
    /// From the start of the texture.
    pub offset: u64,
    pub stencil: bool,
    pub layout: Layout,
}

/// Every data plane of a texture (depth, then stencil), placed one after
/// the other.
///
/// shortcut: no compression metadata planes (HTILE, CMASK, FMASK, DCC);
/// the console adds them to render targets and depth buffers unless the
/// description denies them, so those are smaller here than on the console.
/// The host GPU renders them, so nothing reads that memory; add the planes
/// if a title sizes a pool from console sizes and runs out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Texture {
    pub planes: Vec<Plane>,
    pub size: u64,
    pub alignment: u64,
}

impl Texture {
    pub fn new(desc: &TextureDesc) -> Result<Texture, Error> {
        let f = format(desc.format).ok_or(Error::Invalid)?;
        let depth3d = if desc.dimension == Dimension::Tex3d {
            desc.depth_or_array
        } else {
            1
        };
        let mips = match desc.mips {
            0 => 32 - desc.width.max(desc.height).max(depth3d).max(1).leading_zeros(),
            n => n,
        };
        let plane = |bytes| Desc {
            dimension: desc.dimension,
            width: desc.width,
            height: desc.height,
            depth: desc.depth_or_array,
            mips,
            element_bytes: bytes,
            block: f.block,
            samples: desc.samples.max(1),
            swizzle: desc.swizzle,
        };
        let mut planes = vec![Plane {
            offset: 0,
            stencil: false,
            layout: Layout::new(&plane(f.bytes))?,
        }];
        if f.stencil {
            let layout = Layout::new(&plane(1))?;
            let offset = planes[0].layout.size.next_multiple_of(layout.alignment);
            planes.push(Plane {
                offset,
                stencil: true,
                layout,
            });
        }
        let last = &planes[planes.len() - 1];
        let size = last.offset + last.layout.size;
        let alignment = planes.iter().map(|p| p.layout.alignment).max().unwrap_or(1);
        Ok(Texture {
            planes,
            size,
            alignment,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_depth_pitch_must_cover_the_last_active_row() {
        let pixels = [1, 2, 0xcc, 0xcc, 3, 4, 5, 6, 0xcc, 0xcc, 7, 8];
        for swizzle in [Swizzle::LINEAR, Swizzle::SW_4KB_S] {
            let layout = Layout::new(&Desc {
                dimension: Dimension::Tex3d,
                depth: 2,
                width: 2,
                height: 2,
                mips: 2,
                element_bytes: 1,
                block: 1,
                samples: 1,
                swizzle,
            })
            .unwrap();
            let mut tiled = vec![0xaa; layout.size as usize];
            let mut back = [0xcc; 12];
            for pitch in [0, 5] {
                assert_eq!(
                    layout.tile(&mut tiled, 0, 0, &pixels, 4, pitch),
                    Err(Error::TooSmall)
                );
                assert!(tiled.iter().all(|&b| b == 0xaa));
                assert_eq!(
                    layout.detile(&tiled, 0, 0, &mut back, 4, pitch),
                    Err(Error::TooSmall)
                );
                assert_eq!(back, [0xcc; 12]);
            }
            // The next slice may start immediately after the last active pixel.
            layout.tile(&mut tiled, 0, 0, &pixels, 4, 6).unwrap();
            layout.detile(&tiled, 0, 0, &mut back, 4, 6).unwrap();
            assert_eq!(back, pixels);
            // Mip 1 has only one slice and needs no depth pitch.
            layout.tile(&mut tiled, 1, 0, &[42], 1, 0).unwrap();
            let mut mip = [0];
            layout.detile(&tiled, 1, 0, &mut mip, 1, 0).unwrap();
            assert_eq!(mip, [42]);
        }
    }

    fn verify_roundtrip(desc: Desc, mip: u32, slice: u32, extra_pitch: usize) {
        verify_roundtrip_after(desc, mip, slice, extra_pitch, &|| {});
    }

    fn verify_roundtrip_after(
        desc: Desc,
        mip: u32,
        slice: u32,
        extra_pitch: usize,
        ready: &dyn Fn(),
    ) {
        let layout = Layout::new(&desc).expect("valid layout");
        let m = &layout.mips[mip as usize];
        let n = desc.element_bytes as usize;
        let row_bytes = m.width as usize * n;
        let row_pitch = row_bytes + extra_pitch;
        let depth_pitch = row_pitch * m.height as usize;

        let mut tiled = vec![0u8; layout.size as usize];
        for (i, b) in tiled.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(131) ^ (i >> 7)) & 0xFF) as u8;
        }
        let mut linear = vec![0xAAu8; depth_pitch * m.depth as usize];
        ready();
        layout
            .detile(&tiled, mip, slice, &mut linear, row_pitch, depth_pitch)
            .expect("detile");

        let step_x = (m.width / 17).max(1);
        let step_y = (m.height / 17).max(1);
        for z in 0..m.depth {
            let z_coord = if desc.dimension == Dimension::Tex3d {
                z
            } else {
                slice
            };
            for y in (0..m.height).step_by(step_y as usize) {
                for x in (0..m.width).step_by(step_x as usize) {
                    let off = layout.offset(mip, x, y, z_coord).unwrap() as usize;
                    let lin = z as usize * depth_pitch + y as usize * row_pitch + x as usize * n;
                    assert_eq!(&linear[lin..lin + n], &tiled[off..off + n]);
                }
            }
        }

        let mut retiled = vec![0u8; layout.size as usize];
        layout
            .tile(&mut retiled, mip, slice, &linear, row_pitch, depth_pitch)
            .expect("tile");
        let mut redetiled = vec![0x55u8; depth_pitch * m.depth as usize];
        layout
            .detile(&retiled, mip, slice, &mut redetiled, row_pitch, depth_pitch)
            .expect("re-detile");
        for z in 0..m.depth as usize {
            for y in 0..m.height as usize {
                let off = z * depth_pitch + y * row_pitch;
                assert_eq!(
                    &redetiled[off..off + row_bytes],
                    &linear[off..off + row_bytes]
                );
            }
        }
    }

    #[test]
    fn detile_of_a_large_mip_bands_its_tile_rows() {
        for extra_pitch in [0, 64] {
            verify_roundtrip(
                Desc {
                    dimension: Dimension::Tex2d,
                    width: 2048,
                    height: 2048,
                    depth: 1,
                    mips: 1,
                    element_bytes: 4,
                    block: 1,
                    samples: 1,
                    swizzle: Swizzle::SW_64KB_S,
                },
                0,
                0,
                extra_pitch,
            );
        }
    }

    #[test]
    fn detile_of_a_3d_mip_bands_rows_across_its_slices() {
        for extra_pitch in [0, 64] {
            verify_roundtrip(
                Desc {
                    dimension: Dimension::Tex3d,
                    width: 256,
                    height: 256,
                    depth: 64,
                    mips: 1,
                    element_bytes: 4,
                    block: 1,
                    samples: 1,
                    swizzle: Swizzle::SW_64KB_S,
                },
                0,
                0,
                extra_pitch,
            );
        }
    }

    #[test]
    fn detile_helpers_are_bounded_across_callers() {
        let busy = AtomicUsize::new(0);
        let a = Helpers::take(&busy, DETILE_HELPERS);
        assert_eq!(a.0, DETILE_HELPERS);
        let b = Helpers::take(&busy, 3);
        assert_eq!(b.0, 0);
        drop(a);
        let c = Helpers::take(&busy, DETILE_HELPERS - 1);
        let d = Helpers::take(&busy, 3);
        assert_eq!((c.0, d.0), (DETILE_HELPERS - 1, 1));
        drop((b, c, d));
        assert_eq!(busy.load(Ordering::SeqCst), 0);

        let peak = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..2000 {
                        let h = Helpers::take(&busy, 3);
                        peak.fetch_max(busy.load(Ordering::SeqCst), Ordering::SeqCst);
                        drop(h);
                    }
                });
            }
        });
        assert!(peak.load(Ordering::SeqCst) <= DETILE_HELPERS);
        assert_eq!(busy.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn large_detiles_at_once_share_the_helpers() {
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|s| {
            for extra_pitch in [0, 64, 0, 64] {
                let start = &start;
                s.spawn(move || {
                    verify_roundtrip_after(
                        Desc {
                            dimension: Dimension::Tex2d,
                            width: 2048,
                            height: 2048,
                            depth: 1,
                            mips: 1,
                            element_bytes: 4,
                            block: 1,
                            samples: 1,
                            swizzle: Swizzle::SW_64KB_S,
                        },
                        0,
                        0,
                        extra_pitch,
                        &|| {
                            start.wait();
                        },
                    );
                });
            }
        });
    }

    fn desc(
        dimension: Dimension,
        [width, height, depth]: [u32; 3],
        mips: u32,
        element_bytes: u32,
        block: u32,
        swizzle: Swizzle,
    ) -> Desc {
        Desc {
            dimension,
            width,
            height,
            depth,
            mips,
            element_bytes,
            block,
            samples: 1,
            swizzle,
        }
    }

    fn fill_pattern(buf: &mut [u8], seed: u64) {
        let mut x = seed ^ 0x9e37_79b9_7f4a_7c15;
        for chunk in buf.chunks_mut(8) {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            let bytes = x.wrapping_mul(0x2545_f491_4f6c_dd1d).to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
    }

    fn verify_layout(d: Desc, extra_row_pad: usize) {
        let layout = Layout::new(&d).expect("valid layout");
        assert!(layout.addressable());
        let mut tiled = vec![0u8; layout.size as usize];
        fill_pattern(&mut tiled, 0x1234_5678);
        let bpe = d.element_bytes as usize;
        let slices = if d.dimension == Dimension::Tex3d {
            1
        } else {
            layout.slices
        };

        for mip in 0..d.mips {
            let m = &layout.mips[mip as usize];
            let row_bytes = m.width as usize * bpe;
            let row_pitch = (row_bytes + extra_row_pad).next_multiple_of(256);
            let depth_pitch = row_pitch * m.height as usize;
            let linear_len = depth_pitch * m.depth as usize;
            let mut linear = vec![0xAAu8; linear_len];

            for slice in 0..slices {
                linear.fill(0xAA);
                layout
                    .detile(&tiled, mip, slice, &mut linear, row_pitch, depth_pitch)
                    .unwrap();
                let mut retiled = vec![0x5Au8; layout.size as usize];
                layout
                    .tile(&mut retiled, mip, slice, &linear, row_pitch, depth_pitch)
                    .unwrap();

                for z in 0..m.depth {
                    let z_arg = if d.dimension == Dimension::Tex3d {
                        z
                    } else {
                        slice
                    };
                    for y in 0..m.height {
                        for x in 0..m.width {
                            let off = layout.offset(mip, x, y, z_arg).unwrap() as usize;
                            let lin =
                                z as usize * depth_pitch + y as usize * row_pitch + x as usize * bpe;
                            assert_eq!(
                                &linear[lin..lin + bpe],
                                &tiled[off..off + bpe],
                                "detile {d:?} m={mip} ({x},{y},{z})"
                            );
                            assert_eq!(
                                &retiled[off..off + bpe],
                                &tiled[off..off + bpe],
                                "tile {d:?} m={mip} ({x},{y},{z})"
                            );
                        }
                    }
                }

                // Also verify detile on a truncated buffer of exact `bytes_from(mip)` length.
                let min_bytes = layout.bytes_from(mip) as usize;
                if min_bytes < tiled.len() {
                    let mut linear_min = vec![0x55u8; linear_len];
                    layout
                        .detile(
                            &tiled[..min_bytes],
                            mip,
                            slice,
                            &mut linear_min,
                            row_pitch,
                            depth_pitch,
                        )
                        .unwrap();
                    for z in 0..m.depth {
                        for y in 0..m.height {
                            let row = z as usize * depth_pitch + y as usize * row_pitch;
                            assert_eq!(
                                &linear_min[row..row + row_bytes],
                                &linear[row..row + row_bytes]
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn detile_and_tile_match_offset_across_2d_swizzles_sizes_and_mips() {
        let swizzles = [
            Swizzle::LINEAR,
            Swizzle::SW_256B_S,
            Swizzle::SW_256B_D,
            Swizzle::SW_4KB_S,
            Swizzle::SW_4KB_D,
            Swizzle::SW_64KB_S,
            Swizzle::SW_64KB_D,
        ];
        // Power-of-two, odd, non-block-aligned, partial/multi macro-tiles, and mip tails.
        let shapes: &[(u32, u32, u32, u32)] = &[
            (1, 1, 1, 1),
            (3, 5, 1, 1),
            (13, 7, 1, 4),
            (65, 67, 1, 7),
            (128, 128, 2, 8),
            (260, 132, 1, 5),
        ];
        for swizzle in swizzles {
            for &bpe in &[1u32, 2, 4, 8, 16] {
                let blk = if bpe >= 8 { 4 } else { 1 };
                for &(w, h, depth, mips) in shapes {
                    verify_layout(
                        desc(
                            Dimension::Tex2d,
                            [w * blk, h * blk, depth],
                            mips,
                            bpe,
                            blk,
                            swizzle,
                        ),
                        0,
                    );
                }
            }
        }
    }

    #[test]
    fn detile_and_tile_match_offset_for_non_minimal_pitch_and_odd_blocks() {
        for swizzle in [
            Swizzle::SW_64KB_S,
            Swizzle::SW_64KB_D,
            Swizzle::SW_4KB_S,
            Swizzle::SW_4KB_D,
        ] {
            for &bpe in &[1u32, 2, 4, 8, 16] {
                verify_layout(
                    desc(Dimension::Tex2d, [197, 131, 1], 4, bpe, 1, swizzle),
                    512,
                );
            }
        }
    }

    #[test]
    fn odd_bc_mips_accept_the_exact_tiled_prefix() {
        for element_bytes in [8, 16] {
            let d = desc(
                Dimension::Tex2d,
                [517, 269, 1],
                8,
                element_bytes,
                4,
                Swizzle::SW_4KB_D,
            );
            verify_layout(d, 17);

            let layout = Layout::new(&d).unwrap();
            // Test both a standard mip and the first mip sharing the tail.
            for mip in [1, layout.first_tail_mip] {
                let m = &layout.mips[mip as usize];
                let row_pitch = m.width as usize * element_bytes as usize + 5;
                let depth_pitch = row_pitch * m.height as usize;
                let mut linear = vec![0x3C; depth_pitch];
                let tiled_len = layout.bytes_from(mip) as usize;
                assert!(tiled_len < layout.size as usize);
                let mut tiled = vec![0x5A; tiled_len];

                layout.tile(&mut tiled, mip, 0, &linear, row_pitch, depth_pitch).unwrap();
                layout.detile(&tiled, mip, 0, &mut linear, row_pitch, depth_pitch).unwrap();
                assert!(linear.iter().all(|&b| b == 0x3C));

                assert_eq!(
                    layout.tile(&mut tiled[..tiled_len - 1], mip, 0, &linear, row_pitch, depth_pitch),
                    Err(Error::TooSmall)
                );
                assert_eq!(
                    layout.detile(&tiled[..tiled_len - 1], mip, 0, &mut linear, row_pitch, depth_pitch),
                    Err(Error::TooSmall)
                );
            }
        }
    }

    #[test]
    fn thick_3d_slabs_repeat_the_whole_mip_chain() {
        let d = desc(Dimension::Tex3d, [128, 128, 64], 8, 4, 1, Swizzle::SW_64KB_S);
        let layout = Layout::new(&d).unwrap();
        assert_eq!(layout.block, [32, 32, 16]);
        assert_eq!(layout.slices, 4);
        assert_eq!(layout.first_tail_mip, 3);
        assert_eq!(layout.mips[2].offset, 64 * 1024);
        assert_eq!(layout.mips[1].offset, 128 * 1024);
        assert_eq!(layout.mips[0].offset, 384 * 1024);
        assert_eq!(layout.slice_size, 1408 * 1024);
        assert_eq!(layout.size, 4 * 1408 * 1024);
        assert_eq!(layout.offset(0, 0, 0, 16).unwrap(), 1792 * 1024);
        assert_eq!(layout.offset(1, 0, 0, 16).unwrap(), 1536 * 1024);
        for mip in layout.first_tail_mip..d.mips {
            let tail = layout.mips[mip as usize].tail.unwrap();
            assert_eq!(layout.offset(mip, 0, 0, 0).unwrap(), u64::from(tail.offset));
        }
        verify_layout(d, 0);
    }

    // Seed each copy direction independently at the first texel of slab 1.
    // A round trip alone also passes when both copies use the wrong stride.
    fn check_second_slab_rgba8(layout: &Layout, address: usize) {
        assert_eq!(layout.offset(0, 0, 0, 16).unwrap(), address as u64);
        let row = layout.desc.width as usize * 4;
        let depth = row * layout.desc.height as usize;
        let at = 16 * depth;
        let mut linear = vec![0; depth * layout.desc.depth as usize];
        let mut tiled = vec![0; layout.size as usize];
        tiled[address..address + 4].copy_from_slice(&[1, 2, 3, 4]);
        layout
            .detile(&tiled, 0, 0, &mut linear, row, depth)
            .unwrap();
        assert_eq!(&linear[at..at + 4], &[1, 2, 3, 4]);

        tiled.fill(0);
        linear.fill(0);
        linear[at..at + 4].copy_from_slice(&[5, 6, 7, 8]);
        layout.tile(&mut tiled, 0, 0, &linear, row, depth).unwrap();
        assert_eq!(&tiled[address..address + 4], &[5, 6, 7, 8]);
    }

    #[test]
    fn thick_3d_full_chain_matches_gfx10_slab_addresses() {
        // upstream#3845. Per 16-slice slab, addrlib places one 64 KiB
        // tail block, one block of mip 1 and four blocks of mip 0.
        let tex = Texture::new(&texture(Dimension::Tex3d, [64, 64, 32], 0, 28)).unwrap();
        let layout = &tex.planes[0].layout;
        assert_eq!(layout.block, [32, 32, 16]);
        assert_eq!(layout.first_tail_mip, 2);
        assert_eq!(layout.slices, 2);
        assert_eq!(layout.slice_size, 0x60000);
        assert_eq!(tex.size, 0xc0000);
        assert_eq!(layout.bytes_from(1), 0xc0000);
        assert_eq!(layout.offset(2, 0, 0, 0).unwrap(), 0x8000);
        assert_eq!(layout.offset(1, 0, 0, 0).unwrap(), 0x10000);
        assert_eq!(layout.offset(0, 0, 0, 0).unwrap(), 0x20000);
        check_second_slab_rgba8(layout, 0x80000);
    }

    #[test]
    fn thick_3d_deep_tail_repeats_in_every_slab() {
        let d = desc(Dimension::Tex3d, [16, 16, 64], 7, 4, 1, Swizzle::SW_64KB_S);
        let layout = Layout::new(&d).unwrap();
        assert_eq!(layout.first_tail_mip, 0);
        assert!(layout.mips.iter().all(|m| m.tail.is_some()));
        assert_eq!(layout.slices, 4);
        assert_eq!(layout.slice_size, 0x10000);
        assert_eq!(layout.size, 0x40000);
        // GFX10 SW_64K_S3 places the first tail mip at x=16 (address bit 15).
        check_second_slab_rgba8(&layout, 0x18000);
        assert_eq!(layout.offset(0, 0, 0, 48).unwrap(), 0x38000);
        verify_layout(d, 0);

        let no_chain = Layout::new(&Desc { mips: 1, ..d }).unwrap();
        assert_eq!(no_chain.size, 4 * 64 * 1024);
        assert_eq!(no_chain.offset(0, 0, 0, 48).unwrap(), 3 * 64 * 1024);
    }

    #[test]
    fn thick_3d_partial_slabs_reserve_whole_chains() {
        for (depth, slabs) in [(8, 1), (17, 2)] {
            let d = desc(
                Dimension::Tex3d,
                [64, 64, depth],
                7,
                4,
                1,
                Swizzle::SW_64KB_S,
            );
            let layout = Layout::new(&d).unwrap();
            assert_eq!(layout.slices, slabs);
            assert_eq!(layout.size, u64::from(slabs) * 0x60000);
            assert_eq!(layout.offset(0, 0, 0, depth), Err(Error::Invalid));
            let last = if depth == 8 { 0x20490 } else { 0x80000 };
            assert_eq!(layout.offset(0, 0, 0, depth - 1).unwrap(), last);

            let single = Layout::new(&Desc { mips: 1, ..d }).unwrap();
            assert_eq!(single.slice_size, 0x40000);
            assert_eq!(single.size, u64::from(slabs) * 0x40000);
            assert_eq!(single.mips[0].depth_pitch, slabs * 16);
        }
    }

    #[test]
    fn thick_3d_bc_blocks_match_gfx10_at_the_far_corner() {
        // Altroo's compiled addrlib case on upstream#4123. Coordinates
        // are in 16-byte blocks, including the partial blocks at both edges.
        let d = desc(Dimension::Tex3d, [61, 53, 31], 6, 16, 4, Swizzle::SW_64KB_S);
        let layout = Layout::new(&d).unwrap();
        assert_eq!(layout.offset(0, 15, 13, 30).unwrap(), 0x3fee0);
    }

    #[test]
    fn detile_and_tile_match_offset_for_3d_thick_and_1d() {
        for swizzle in [Swizzle::LINEAR, Swizzle::SW_4KB_S, Swizzle::SW_64KB_S] {
            for &bpe in &[1u32, 2, 4, 8, 16] {
                verify_layout(desc(Dimension::Tex3d, [35, 19, 19], 4, bpe, 1, swizzle), 0);
            }
        }
        for swizzle in [
            Swizzle::LINEAR,
            Swizzle::SW_256B_S,
            Swizzle::SW_4KB_S,
            Swizzle::SW_64KB_S,
        ] {
            for &bpe in &[1u32, 4, 16] {
                verify_layout(desc(Dimension::Tex1d, [137, 1, 3], 3, bpe, 1, swizzle), 0);
            }
        }
    }

    #[test]
    fn detile_and_tile_handle_unaligned_slices_and_tight_pitches() {
        let layout = Layout::new(&desc(
            Dimension::Tex2d,
            [133, 71, 1],
            1,
            4,
            1,
            Swizzle::SW_64KB_S,
        ))
        .unwrap();
        let m = &layout.mips[0];
        let row_pitch = m.width as usize * 4 + 3;
        let depth_pitch = row_pitch * m.height as usize;
        let mut tiled_buf = vec![0u8; layout.size as usize + 3];
        fill_pattern(&mut tiled_buf, 0xABCD_EF01);
        let tiled = &tiled_buf[1..1 + layout.size as usize];
        let mut linear_buf = vec![0xEEu8; depth_pitch + 3];
        let linear = &mut linear_buf[1..1 + depth_pitch];
        let mut retiled_buf = vec![0x33u8; layout.size as usize + 3];
        let retiled = &mut retiled_buf[1..1 + layout.size as usize];

        layout
            .detile(tiled, 0, 0, linear, row_pitch, depth_pitch)
            .unwrap();
        layout
            .tile(retiled, 0, 0, linear, row_pitch, depth_pitch)
            .unwrap();
        for y in 0..m.height {
            for x in 0..m.width {
                let off = layout.offset(0, x, y, 0).unwrap() as usize;
                let lin = y as usize * row_pitch + x as usize * 4;
                assert_eq!(&linear[lin..lin + 4], &tiled[off..off + 4]);
                assert_eq!(&retiled[off..off + 4], &tiled[off..off + 4]);
            }
        }
    }

    #[test]
    fn swizzle_tables_select_coalesced_strips_for_all_thin_patterns() {
        for block_idx in 0..3 {
            for elem_log2 in 0..5 {
                assert_eq!(
                    SWIZZLE_TABLES[0][elem_log2][block_idx].strip,
                    StripKind::Rows4x16
                );
            }
            assert_eq!(SWIZZLE_TABLES[1][0][block_idx].strip, StripKind::SingleRow);
            assert_eq!(SWIZZLE_TABLES[1][1][block_idx].strip, StripKind::Rows4x16);
            assert_eq!(SWIZZLE_TABLES[1][2][block_idx].strip, StripKind::Rows4x16);
            assert_eq!(SWIZZLE_TABLES[1][3][block_idx].strip, StripKind::Rows2x16);
            assert_eq!(SWIZZLE_TABLES[1][4][block_idx].strip, StripKind::Rows2x32);
        }
    }

    #[test]
    fn formats_give_their_element_and_whether_stencil_is_a_plane() {
        let of = |bytes, block, stencil| {
            Some(Format {
                bytes,
                block,
                stencil,
            })
        };
        // R32G32B32A32_FLOAT, R8G8B8A8_UNORM, R8_UNORM, B5G6R5_UNORM.
        assert_eq!(format(2), of(16, 1, false));
        assert_eq!(format(28), of(4, 1, false));
        assert_eq!(format(61), of(1, 1, false));
        assert_eq!(format(85), of(2, 1, false));
        // D32_FLOAT_S8X24_UINT, D24_UNORM_S8_UINT; D32_FLOAT and D16_UNORM
        // have no stencil.
        assert_eq!(format(20), of(4, 1, true));
        assert_eq!(format(45), of(4, 1, true));
        assert_eq!(format(40), of(4, 1, false));
        assert_eq!(format(55), of(2, 1, false));
        // BC1, BC4 in 8-byte blocks; BC3, BC5, BC7 in 16-byte ones.
        assert_eq!(format(71), of(8, 4, false));
        assert_eq!(format(80), of(8, 4, false));
        assert_eq!(format(77), of(16, 4, false));
        assert_eq!(format(83), of(16, 4, false));
        assert_eq!(format(98), of(16, 4, false));
        // UNKNOWN, R32G32B32_FLOAT, R1_UNORM, R8G8_B8G8_UNORM, NV12.
        for dxgi in [0, 6, 66, 68, 103] {
            assert_eq!(format(dxgi), None);
        }
    }

    fn texture(dimension: Dimension, size: [u32; 3], mips: u32, format: u32) -> TextureDesc {
        TextureDesc {
            dimension,
            width: size[0],
            height: size[1],
            depth_or_array: size[2],
            mips,
            format,
            samples: 1,
            swizzle: Swizzle::SW_64KB_S,
        }
    }

    #[test]
    fn a_stencil_plane_follows_the_depth_plane_at_its_own_alignment() {
        // D24_UNORM_S8_UINT: 4-byte depth in 128x128 blocks, 1-byte stencil
        // in 256x256 ones.
        let d = texture(Dimension::Tex2d, [200, 64, 1], 1, 45);

        let tiled = Texture::new(&d).unwrap();
        let linear = Texture::new(&TextureDesc {
            swizzle: Swizzle::LINEAR,
            ..d
        })
        .unwrap();

        let planes = |t: &Texture| -> Vec<(u64, bool, u32, u64)> {
            t.planes
                .iter()
                .map(|p| {
                    (
                        p.offset,
                        p.stencil,
                        p.layout.desc.element_bytes,
                        p.layout.size,
                    )
                })
                .collect()
        };
        assert_eq!(
            planes(&tiled),
            [(0, false, 4, 2 << 16), (2 << 16, true, 1, 1 << 16)]
        );
        assert_eq!((tiled.size, tiled.alignment), (3 << 16, 1 << 16));
        // Rows of 256 bytes or a multiple: 200 texels take 1024 and 256.
        assert_eq!(
            planes(&linear),
            [(0, false, 4, 64 * 1024), (64 * 1024, true, 1, 64 * 256)]
        );
        assert_eq!((linear.size, linear.alignment), (64 * 1280, 256));
        // D32_FLOAT is one plane.
        let depth_only = Texture::new(&TextureDesc { format: 40, ..d }).unwrap();
        assert_eq!(planes(&depth_only), [(0, false, 4, 2 << 16)]);
    }

    #[test]
    fn no_mip_count_means_the_full_chain_of_the_largest_side() {
        let mips = |d: TextureDesc| Texture::new(&d).map(|t| t.planes[0].layout.desc.mips);

        assert_eq!(mips(texture(Dimension::Tex2d, [64, 5, 1], 0, 28)), Ok(7));
        assert_eq!(mips(texture(Dimension::Tex2d, [1, 1, 1], 0, 28)), Ok(1));
        assert_eq!(mips(texture(Dimension::Tex2d, [100, 300, 1], 0, 28)), Ok(9));
        // An array's size is no side; a 3D texture's depth is.
        assert_eq!(mips(texture(Dimension::Tex2d, [4, 4, 64], 0, 28)), Ok(3));
        assert_eq!(mips(texture(Dimension::Tex3d, [4, 4, 64], 0, 28)), Ok(7));
        assert_eq!(mips(texture(Dimension::Tex2d, [64, 64, 1], 3, 28)), Ok(3));
        // A format without a layout, and no size.
        assert_eq!(
            mips(texture(Dimension::Tex2d, [64, 64, 1], 1, 6)),
            Err(Error::Invalid)
        );
        assert_eq!(
            mips(texture(Dimension::Tex2d, [0, 64, 1], 0, 28)),
            Err(Error::Invalid)
        );
    }

    #[test]
    fn descriptions_that_make_no_texture_are_refused() {
        let good = desc(Dimension::Tex2d, [64, 64, 1], 1, 4, 1, Swizzle::SW_64KB_S);
        assert!(Layout::new(&good).is_ok());
        let bad = [
            Desc { width: 0, ..good },
            Desc {
                height: MAX_EXTENT + 1,
                ..good
            },
            Desc { depth: 0, ..good },
            Desc { mips: 0, ..good },
            Desc {
                mips: MAX_MIPS + 1,
                ..good
            },
            Desc {
                element_bytes: 3,
                ..good
            },
            Desc {
                element_bytes: 32,
                ..good
            },
            Desc { block: 2, ..good },
            Desc { samples: 3, ..good },
            Desc {
                samples: 16,
                ..good
            },
            // Multisampling is for 2D textures without mips.
            Desc {
                samples: 4,
                mips: 2,
                ..good
            },
            Desc {
                samples: 4,
                dimension: Dimension::Tex3d,
                ..good
            },
            Desc {
                dimension: Dimension::Tex1d,
                ..good
            },
            // No such mode, and one a 3D texture cannot use.
            Desc {
                swizzle: Swizzle(3),
                ..good
            },
            Desc {
                dimension: Dimension::Tex3d,
                swizzle: Swizzle::SW_256B_S,
                ..good
            },
        ];
        for d in bad {
            assert_eq!(Layout::new(&d), Err(Error::Invalid), "{d:?}");
        }
    }

    #[test]
    fn positions_outside_a_mip_and_xor_modes_have_no_offset() {
        let d = desc(Dimension::Tex2d, [64, 32, 2], 3, 4, 1, Swizzle::SW_64KB_S);
        let layout = Layout::new(&d).unwrap();

        assert!(layout.offset(2, 15, 7, 1).is_ok());
        assert_eq!(layout.offset(2, 16, 7, 1), Err(Error::Invalid));
        assert_eq!(layout.offset(2, 15, 8, 1), Err(Error::Invalid));
        assert_eq!(layout.offset(2, 15, 7, 2), Err(Error::Invalid));
        assert_eq!(layout.offset(3, 0, 0, 0), Err(Error::Invalid));
        assert_eq!(
            (layout.subresource_depth(2), layout.subresource_depth(3)),
            (1, 0)
        );

        let xor = Layout::new(&Desc {
            swizzle: Swizzle::SW_64KB_S_X,
            ..d
        })
        .unwrap();
        assert!(!xor.addressable());
        assert_eq!(xor.size, layout.size);
        assert_eq!(xor.offset(0, 0, 0, 0), Err(Error::Unsupported));
        assert_eq!(xor.offset(0, 64, 0, 0), Err(Error::Invalid));
        let mut linear = [0; 64 * 32 * 4];
        let tiled = vec![0; xor.size as usize];
        assert_eq!(
            xor.detile(&tiled, 0, 0, &mut linear, 256, 0),
            Err(Error::Unsupported)
        );
    }

    #[test]
    fn copies_refuse_buffers_and_pitches_too_small_for_the_mip() {
        let d = desc(Dimension::Tex2d, [64, 32, 2], 1, 4, 1, Swizzle::SW_4KB_S);
        let layout = Layout::new(&d).unwrap();
        let mut tiled = vec![0; layout.size as usize];
        let mut linear = vec![0; 256 * 32];

        assert_eq!(layout.detile(&tiled, 0, 1, &mut linear, 256, 0), Ok(()));
        assert_eq!(layout.tile(&mut tiled, 0, 1, &linear, 256, 0), Ok(()));
        // No such mip or slice.
        assert_eq!(
            layout.detile(&tiled, 1, 0, &mut linear, 256, 0),
            Err(Error::Invalid)
        );
        assert_eq!(
            layout.detile(&tiled, 0, 2, &mut linear, 256, 0),
            Err(Error::Invalid)
        );
        // Rows closer than their bytes, and rows that leave the buffer: the
        // last one needs only its own bytes.
        let too_small = Err(Error::TooSmall);
        assert_eq!(layout.detile(&tiled, 0, 0, &mut linear, 255, 0), too_small);
        assert_eq!(layout.detile(&tiled, 0, 0, &mut linear, 257, 0), too_small);
        assert_eq!(
            layout.detile(&tiled, 0, 0, &mut linear, usize::MAX, 0),
            too_small
        );
        let last = 31 * 256 + 255;
        assert_eq!(
            layout.detile(&tiled, 0, 0, &mut linear[..last], 256, 0),
            too_small
        );
        assert_eq!(
            layout.tile(&mut tiled, 0, 0, &linear[..last], 256, 0),
            too_small
        );
        // Tiled memory short of the texture.
        let short = layout.size as usize - 1;
        assert_eq!(
            layout.detile(&tiled[..short], 0, 0, &mut linear, 256, 0),
            too_small
        );
        assert_eq!(
            layout.tile(&mut tiled[..short], 0, 0, &linear, 256, 0),
            too_small
        );
    }

    #[test]
    #[ignore = "benchmark"]
    fn texture_detile_tile_throughput() {
        use std::hint::black_box;
        use std::time::Instant;

        let cases: &[(&str, Desc, usize)] = &[
            (
                "4K BC7 SW_64KB_S (16B)",
                desc(Dimension::Tex2d, [4096, 4096, 1], 1, 16, 4, Swizzle::SW_64KB_S),
                32,
            ),
            (
                "4K BC1 SW_64KB_S (8B)",
                desc(Dimension::Tex2d, [4096, 4096, 1], 1, 8, 4, Swizzle::SW_64KB_S),
                64,
            ),
            (
                "2K RGBA8 SW_64KB_S (4B)",
                desc(Dimension::Tex2d, [2048, 2048, 1], 1, 4, 1, Swizzle::SW_64KB_S),
                32,
            ),
            (
                "2K R16 SW_64KB_S (2B)",
                desc(Dimension::Tex2d, [2048, 2048, 1], 1, 2, 1, Swizzle::SW_64KB_S),
                64,
            ),
            (
                "2K R8 SW_64KB_S (1B)",
                desc(Dimension::Tex2d, [2048, 2048, 1], 1, 1, 1, Swizzle::SW_64KB_S),
                64,
            ),
            (
                "4K BC7 SW_64KB_D (16B)",
                desc(Dimension::Tex2d, [4096, 4096, 1], 1, 16, 4, Swizzle::SW_64KB_D),
                32,
            ),
            (
                "2K RGBA8 SW_64KB_D (4B)",
                desc(Dimension::Tex2d, [2048, 2048, 1], 1, 4, 1, Swizzle::SW_64KB_D),
                32,
            ),
            (
                "1K BC7 SW_4KB_S (16B)",
                desc(Dimension::Tex2d, [1024, 1024, 1], 1, 16, 4, Swizzle::SW_4KB_S),
                256,
            ),
        ];

        for &(label, d, iters) in cases {
            let layout = Layout::new(&d).unwrap();
            let m = &layout.mips[0];
            let row_pitch = (m.width as usize * d.element_bytes as usize).next_multiple_of(256);
            let depth_pitch = row_pitch * m.height as usize;
            let bytes = m.width as usize * m.height as usize * d.element_bytes as usize;
            let mut tiled = vec![0u8; layout.size as usize];
            fill_pattern(&mut tiled, 0xCAFE_BABE);
            let mut linear = vec![0u8; depth_pitch];

            layout
                .detile(&tiled, 0, 0, &mut linear, row_pitch, depth_pitch)
                .unwrap();
            let t0 = Instant::now();
            for _ in 0..iters {
                layout
                    .detile(
                        black_box(&tiled),
                        0,
                        0,
                        black_box(&mut linear),
                        row_pitch,
                        depth_pitch,
                    )
                    .unwrap();
            }
            let dt_detile = t0.elapsed();

            layout
                .tile(&mut tiled, 0, 0, &linear, row_pitch, depth_pitch)
                .unwrap();
            let t1 = Instant::now();
            for _ in 0..iters {
                layout
                    .tile(
                        black_box(&mut tiled),
                        0,
                        0,
                        black_box(&linear),
                        row_pitch,
                        depth_pitch,
                    )
                    .unwrap();
            }
            let dt_tile = t1.elapsed();

            let total_gb = (bytes * iters) as f64 / 1e9;
            eprintln!(
                "{label:<25} detile: {:6.2} GB/s ({:6.2} ms/tex) | tile: {:6.2} GB/s ({:6.2} ms/tex)",
                total_gb / dt_detile.as_secs_f64(),
                dt_detile.as_secs_f64() * 1e3 / iters as f64,
                total_gb / dt_tile.as_secs_f64(),
                dt_tile.as_secs_f64() * 1e3 / iters as f64,
            );
        }

        let d = desc(
            Dimension::Tex2d,
            [4096, 4096, 1],
            13,
            16,
            4,
            Swizzle::SW_64KB_S,
        );
        let t2 = Instant::now();
        for _ in 0..100_000 {
            black_box(Layout::new(black_box(&d)).unwrap());
        }
        eprintln!(
            "Layout::new (4K BC7 13m):  {:6.1} ns/call",
            t2.elapsed().as_secs_f64() * 1e9 / 100_000.0
        );
    }
}
