//! Console primitive types the host lacks. A rectangle list gives three
//! corners per rectangle, the second the one between the other two, and
//! the hardware adds the fourth at `v0 + v2 - v1` (the title's
//! full-screen rectangles come as top left, bottom left, bottom right); on
//! the host each rectangle becomes two triangles, with the fourth vertex
//! made from the other three on the CPU.
//!
//! shortcut: the fourth vertex is computed from vertex inputs, not from
//! vertex shader outputs as the hardware does; that is the same for vertex
//! shaders linear in their inputs (blits, 2D quads). Inputs in formats
//! [`components`] does not know keep the first vertex's value, and so do
//! components past the end of the vertex (an element that reaches into the
//! next one, which the layout allows).
//!
//! A pipeline the title makes for rectangles completes them on the GPU
//! instead, in a geometry stage (`victory_shader::emit::rect_list_gs`):
//! from the vertex shader's outputs, whichever vertex the corner is, for
//! direct, indexed and indirect draws alike. This expansion is what is
//! left for a pipeline that could not get that stage.

#[derive(Clone, Copy)]
struct ResolvedElement {
    offset: usize,
    count: usize,
    kind: Kind,
}

/// Expands `rects` rectangles of `stride`-byte vertices from `src` into six
/// vertices each in `dst`: `(v0, v1, v2)` and `(v0, v2, v3)`, so both
/// triangles turn the same way. `elements` are (byte offset, format).
pub(crate) fn expand_rects(
    src: &[u8],
    dst: &mut [u8],
    stride: usize,
    elements: impl Iterator<Item = (u32, u32)>,
) {
    let resolved: smallvec::SmallVec<[ResolvedElement; 16]> = elements
        .filter_map(|(offset, format)| {
            let at = offset as usize;
            let (n, kind) = components(format)?;
            let inside = stride.saturating_sub(at) / kind.bytes();
            let count = n.min(inside);
            (count > 0).then_some(ResolvedElement { offset: at, count, kind })
        })
        .collect();

    for (rect, out) in src
        .chunks_exact(3 * stride)
        .zip(dst.chunks_exact_mut(6 * stride))
    {
        let v0 = &rect[..stride];
        let v1 = &rect[stride..2 * stride];
        let v2 = &rect[2 * stride..];
        out[..3 * stride].copy_from_slice(rect);
        out[3 * stride..4 * stride].copy_from_slice(v0);
        out[4 * stride..5 * stride].copy_from_slice(v2);
        let fourth = &mut out[5 * stride..];
        fourth.copy_from_slice(v0);
        for elem in &resolved {
            let at = elem.offset;
            match elem.kind {
                Kind::F32 => {
                    for c in 0..elem.count {
                        let o = at + c * 4;
                        let a = f32::from_le_bytes(v0[o..o + 4].try_into().unwrap());
                        let b = f32::from_le_bytes(v1[o..o + 4].try_into().unwrap());
                        let d = f32::from_le_bytes(v2[o..o + 4].try_into().unwrap());
                        fourth[o..o + 4].copy_from_slice(&(a + d - b).to_le_bytes());
                    }
                }
                Kind::F16 => {
                    for c in 0..elem.count {
                        let o = at + c * 2;
                        let a = half_to_f32(u16::from_le_bytes([v0[o], v0[o + 1]]));
                        let b = half_to_f32(u16::from_le_bytes([v1[o], v1[o + 1]]));
                        let d = half_to_f32(u16::from_le_bytes([v2[o], v2[o + 1]]));
                        fourth[o..o + 2].copy_from_slice(&f32_to_half(a + d - b).to_le_bytes());
                    }
                }
                Kind::Unorm16 => {
                    for c in 0..elem.count {
                        let o = at + c * 2;
                        let a = i32::from(u16::from_le_bytes([v0[o], v0[o + 1]]));
                        let b = i32::from(u16::from_le_bytes([v1[o], v1[o + 1]]));
                        let d = i32::from(u16::from_le_bytes([v2[o], v2[o + 1]]));
                        fourth[o..o + 2]
                            .copy_from_slice(&((a + d - b).clamp(0, 65535) as u16).to_le_bytes());
                    }
                }
                Kind::Unorm8 => {
                    for c in 0..elem.count {
                        let o = at + c;
                        fourth[o] = (i32::from(v0[o]) + i32::from(v2[o]) - i32::from(v1[o]))
                            .clamp(0, 255) as u8;
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    F32,
    F16,
    Unorm8,
    Unorm16,
}

/// Component count and kind of the vertex formats rectangles use.
fn components(format: u32) -> Option<(usize, Kind)> {
    Some(match format {
        2 => (4, Kind::F32),
        6 => (3, Kind::F32),
        16 => (2, Kind::F32),
        41 => (1, Kind::F32),
        10 => (4, Kind::F16),
        34 => (2, Kind::F16),
        54 => (1, Kind::F16),
        11 => (4, Kind::Unorm16),
        35 => (2, Kind::Unorm16),
        28 | 29 | 87 | 91 => (4, Kind::Unorm8),
        _ => return None,
    })
}

impl Kind {
    fn bytes(self) -> usize {
        match self {
            Kind::F32 => 4,
            Kind::F16 | Kind::Unorm16 => 2,
            Kind::Unorm8 => 1,
        }
    }
}

pub(crate) fn half_to_f32(h: u16) -> f32 {
    const HALF_SUBNORMAL_SCALE: f32 = f32::from_bits(0x3380_0000); // 2^-24
    let sign = u32::from(h >> 15) << 31;
    let exp = u32::from((h >> 10) & 0x1f);
    let man = u32::from(h & 0x3ff);
    let bits = match (exp, man) {
        (0, 0) => sign,
        // Subnormal: scale the mantissa.
        (0, m) => {
            let v = m as f32 * HALF_SUBNORMAL_SCALE;
            return if sign != 0 { -v } else { v };
        }
        (31, m) => sign | 0x7f80_0000 | m << 13,
        (e, m) => sign | (e + 112) << 23 | m << 13,
    };
    f32::from_bits(bits)
}

fn f32_to_half(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    let man = bits & 0x7f_ffff;
    if exp >= 31 {
        return sign | 0x7c00; // too large: infinity
    }
    if exp <= 0 {
        if exp < -10 {
            return sign; // below half the smallest subnormal: zero
        }
        // Half subnormals are `m * 2^-24`. An f32 in this range is still
        // normal (exponent field >= 1), so its significand has the implicit
        // leading 1; shift it into the half mantissa, rounding to even.
        let sig = (1u32 << 23) | man;
        let shift = (14 - exp) as u32;
        let halfway = 1u32 << (shift - 1);
        let q = sig >> shift;
        let r = sig & ((1u32 << shift) - 1);
        let m = q + u32::from(r > halfway || (r == halfway && (q & 1) != 0));
        return sign | m as u16;
    }
    // Rounded to nearest: a carry out of the mantissa is added into the
    // exponent (`2 - 2^-12` is 2.0); at most it reaches infinity, 0x7c00.
    let half = (exp as u32) << 10;
    sign | (half + ((man + 0x1000) >> 13)) as u16
}
