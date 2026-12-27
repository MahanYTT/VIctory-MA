//! PS5-Pro-style alpha-tested foliage shadows in ray-traced sun shadow passes
//! (`VICTORY_SUN_ALPHA_RT=1`, opt-in default off).
//!
//! The Xbox sun-trace compute programs accept a non-opaque triangle from its
//! material record alone, so foliage casts the whole card it is drawn on.
//! Where the material record leaves the decision open (`CHOICE & 0x30 == 0`),
//! this pass reads the triangle's index/vertex buffers and alpha texture from
//! the SM 6.6 `ResourceDescriptorHeap`, computes a cone-based mip LOD from the
//! sun penumbra width the shader already calculates (`s_buffer_load` at offsets
//! `0xb0` and `0xc0` followed by its lerp/blend FMA sequence), compares the
//! sampled alpha against the record's threshold, and tests the second UV
//! palette layer (`0.125`) when `FLAGS & (1 << 18)` is set. The continuation
//! walk behind a near back face commits every active candidate unconditionally.
//!
//! If the switch is off, the program is not one of the near sun-trace shaders,
//! the site is not part of a near / continuation / far triple, the cone-width
//! pattern does not match in full, or any required root binding or dominating
//! SSA value is absent, the pass fails closed and leaves the shader untouched.

use std::collections::{HashMap, HashSet};

use super::super::super::by_hash;
use super::super::super::shader::{
    BYTES_PLACE, SLOT_SHIFTS, SLOT_STRIDES, SLOT_STRIDES_COUNT, SLOT_TABLES, TABLE_SLOT_MASK,
    VIEW_STRIDE_BITS, flags, heap_view_slot, view_title_limit,
};
use super::super::super::sites::{self, Site, Synthetic};
use super::super::{Attr, Bin, Cast, Lower, Shader, Term, V, Val, pred};
use crate::gfx10::{Fields, NULL, Operand, Valu};
use crate::ir::{Inst, Program, Reg, Value};
use crate::native::RootType;

/// 32-bit FNV-1a program IDs of the near ray-traced sun-shadow shaders.
/// The far-only variants run no candidate code of their own for a triangle.
pub const SUN_TRACE_IDS: [u32; 10] = [
    0x9f5e_fd21,
    0x44d5_1a6b,
    0x8740_6d32,
    0x76bc_4f8e,
    0x1ecc_6bdc,
    0xcb27_e24b,
    0xed16_b197,
    0xf382_4cb5,
    0x4625_ca4e,
    0xc62f_8300,
];

/// Byte offsets in the program's first descriptor table (`s4`): palette and material records.
const PALETTE: u32 = 0xc0;
const RECORDS: u32 = 0x100;

/// Byte offsets within a material record.
const FLAGS: u32 = 0;
const CHOICE: u32 = 4;
const INDICES: u32 = 12;
const VERTICES: u32 = 16;
const TEXTURE: u32 = 52;
const LAYERS: u32 = 56;
const UV_SCALE_OFFSET: [u32; 4] = [68, 72, 76, 80];
const THRESHOLD: u32 = 84;

/// Byte offsets within a vertex buffer header: stream descriptions and packed UV scale.
const LAYER_STREAM: u32 = 4;
const UV_STREAMS: [u32; 2] = [12, 16];
const UV_SCALE: u32 = 124;

/// Byte offsets within a palette layer block.
const PALETTE_UV_ROWS: [u32; 2] = [528, 656];
const PALETTE_TEXTURE: u32 = 1936;

/// Wrap, bilinear, linear mip (`SQ_IMG_SAMP_WORD0..3`).
const SAMPLER_WORDS: [u32; 4] = [0, 0x00c0_0000, 0x1850_0000, 0];

/// Maximum instruction distance between consecutive steps of the cone-width pattern.
const WINDOW: u32 = 8;

/// Parses `VICTORY_SUN_ALPHA_RT` (opt-in: enabled only for `"1"`, `"on"`, `"true"`, `"yes"`).
pub(crate) fn parse_sun_alpha_rt(value: Option<&str>) -> bool {
    value.map(str::trim).is_some_and(|s| {
        s == "1"
            || s.eq_ignore_ascii_case("on")
            || s.eq_ignore_ascii_case("true")
            || s.eq_ignore_ascii_case("yes")
    })
}

/// Whether `VICTORY_SUN_ALPHA_RT` is enabled (opt-in, default off).
pub(in crate::emit) fn sun_alpha_rt() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| parse_sun_alpha_rt(std::env::var("VICTORY_SUN_ALPHA_RT").ok().as_deref()))
}

/// 32-bit FNV-1a digest of a program's stored GFX10 machine code bytes.
pub(in crate::emit) fn program_id(code: &[u8]) -> u32 {
    code.iter().fold(0x811c_9dc5u32, |h, &b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    })
}

/// Whether `id` (from [`program_id`]) is one of the near ray-traced sun-shadow shaders.
pub(in crate::emit) fn sun_trace(id: u32) -> bool {
    SUN_TRACE_IDS.contains(&id)
}

/// Which walk of a near / continuation / far sun-trace triple a candidate-body site is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SunWalk {
    Near,
    Continuation,
}

/// Classifies site `index` within a program's `sites` when they form
/// near / continuation / far triples (near and continuation have candidate
/// bodies; far does not). Fails closed with `None` for any other layout.
pub(crate) fn classify_sun_walk(sites: &[Site], index: usize) -> Option<SunWalk> {
    if sites.is_empty() || !sites.len().is_multiple_of(3) || index >= sites.len() {
        return None;
    }
    for triple in sites.chunks_exact(3) {
        if triple[0].body.is_none() || triple[1].body.is_none() || triple[2].body.is_some() {
            return None;
        }
    }
    match index % 3 {
        0 => Some(SunWalk::Near),
        1 => Some(SunWalk::Continuation),
        _ => None,
    }
}

/// The two constant-buffer rows the sun cone's penumbra width is built from (`0xb0`, `0xc0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Base,
    Blend,
}

#[derive(Clone, Copy)]
struct SubState {
    x: u8,
    t: u8,
    t_val: Value,
    from_val: Value,
    row: Row,
    at: u32,
}

#[derive(Clone, Copy)]
enum ConeStep {
    BaseLerp {
        dst_val: Value,
    },
    BlendLerp,
    Blend {
        dst_val: Value,
        base_old: Option<Value>,
        block: usize,
        inst_idx: usize,
    },
}

/// One complete matched sun-cone penumbra width computation in the SSA IR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ConeSite {
    pub base_val: Value,
    pub blend_val: Value,
    pub blend_block: usize,
    pub blend_inst: usize,
}

/// Matched cone-width computations for a sun-trace shader.
#[derive(Clone, Debug)]
pub(in crate::emit) struct SunTrace {
    cones: Vec<ConeSite>,
}

fn plain_valu(v: &Valu) -> bool {
    v.abs == 0
        && v.neg == 0
        && v.opsel == 0
        && !v.clamp
        && v.omod == 0
        && v.sdwa.is_none()
        && v.dpp.is_none()
}

fn vreg(op: Option<&Operand>) -> Option<u8> {
    match op {
        Some(Operand::Vector { reg, dwords: 1 }) => Some(*reg),
        _ => None,
    }
}

fn sreg(op: Option<&Operand>) -> Option<u8> {
    match op {
        Some(Operand::Scalar { code, dwords: 1 }) if *code != NULL => Some(*code),
        _ => None,
    }
}

fn unwrap_copy(copies: &HashMap<Value, Value>, mut v: Value) -> Value {
    for _ in 0..16 {
        match copies.get(&v) {
            Some(&src) if src != v => v = src,
            _ => break,
        }
    }
    v
}

#[derive(Default)]
struct Matcher {
    sub: Option<SubState>,
    c_reg: Option<(u8, Value, u32)>,
    diff_reg: Option<(u8, Value, u32)>,
    base_for_blend: Option<Value>,
    age: u32,
}

impl Matcher {
    fn reset_chain(&mut self) {
        self.sub = None;
        self.c_reg = None;
        self.diff_reg = None;
        self.base_for_blend = None;
    }

    /// Matches both compiler forms of the cone penumbra width sequence:
    /// - Separate lerps + blend:
    ///   `v_sub_f32 t, s[x], s[x+1]`, `v_mad/fma_f32 d, f, t, s[x+1]` (either
    ///   order of `f` and `t`) for each row; then `v_sub_f32 e, c, base` and
    ///   `v_mac/fmac_f32 base, g, e`;
    /// - Folded second row:
    ///   `v_sub_f32 t, s[x], s[x+1]`, `v_sub_f32 e, s[x+1], base`,
    ///   `v_mac/fmac_f32 e, t, f` (`e = c - base`), `v_mac/fmac_f32 base, e, g`.
    fn feed(
        &mut self,
        inst: &Inst,
        block: usize,
        inst_idx: usize,
        rows: &HashMap<(Value, Value), Row>,
        scalar_copies: &HashMap<Value, Value>,
    ) -> Option<ConeStep> {
        self.age = self.age.wrapping_add(1);
        let age = self.age;
        let fresh = |at: u32| age.wrapping_sub(at) <= WINDOW;
        let Fields::Valu(v) = &inst.fields else {
            return None;
        };
        if !plain_valu(v) {
            return None;
        }
        let dst = vreg(v.dst.as_ref());
        let name = inst.name();
        match name {
            "v_sub_f32" => {
                let (a, b_op) = (v.src.first(), v.src.get(1));
                if let (Some(x), Some(y), Some(t)) = (sreg(a), sreg(b_op), dst)
                    && y == x.wrapping_add(1)
                    && let (Some(vx), Some(vy), Some(t_val)) = (
                        inst.read(Reg::S(x)),
                        inst.read(Reg::S(y)),
                        inst.write(Reg::V(t)),
                    )
                {
                    let vx = unwrap_copy(scalar_copies, vx);
                    let vy = unwrap_copy(scalar_copies, vy);
                    if let Some(&row) = rows.get(&(vx, vy)) {
                        self.sub = Some(SubState {
                            x,
                            t,
                            t_val,
                            from_val: vy,
                            row,
                            at: age,
                        });
                        return None;
                    }
                }
                // Folded second row: e = s[x+1] - base.
                if let (Some(y), Some(base_r), Some(e), Some(sub)) =
                    (sreg(a), vreg(b_op), dst, self.sub)
                    && fresh(sub.at)
                    && sub.row == Row::Blend
                    && y == sub.x.wrapping_add(1)
                    && inst
                        .read(Reg::S(y))
                        .is_some_and(|vy| unwrap_copy(scalar_copies, vy) == sub.from_val)
                    && let Some(e_val) = inst.write(Reg::V(e))
                {
                    self.c_reg = Some((e, e_val, age));
                    self.base_for_blend = inst.read(Reg::V(base_r));
                    return None;
                }
                // Separate-lerp blend diff: d = c - base.
                if let Some((c, c_val, at)) = self.c_reg
                    && fresh(at)
                    && vreg(a) == Some(c)
                    && inst.read(Reg::V(c)) == Some(c_val)
                    && let (Some(base_r), Some(d)) = (vreg(b_op), dst)
                    && let Some(d_val) = inst.write(Reg::V(d))
                {
                    self.c_reg = None;
                    self.diff_reg = Some((d, d_val, age));
                    self.base_for_blend = inst.read(Reg::V(base_r));
                }
                None
            }
            "v_mad_f32" | "v_fma_f32" => {
                let sub = self.sub?;
                let [
                    Operand::Vector { reg: a, dwords: 1 },
                    Operand::Vector { reg: b_reg, dwords: 1 },
                    Operand::Scalar { code, dwords: 1 },
                ] = v.src.as_slice()
                else {
                    return None;
                };
                if !fresh(sub.at)
                    || (*a != sub.t && *b_reg != sub.t)
                    || *code != sub.x.wrapping_add(1)
                    || inst.read(Reg::V(sub.t)) != Some(sub.t_val)
                    || !inst
                        .read(Reg::S(*code))
                        .is_some_and(|vy| unwrap_copy(scalar_copies, vy) == sub.from_val)
                {
                    return None;
                }
                self.sub = None;
                let dst_reg = dst?;
                let dst_val = inst.write(Reg::V(dst_reg))?;
                if sub.row == Row::Blend {
                    self.c_reg = Some((dst_reg, dst_val, age));
                    Some(ConeStep::BlendLerp)
                } else {
                    Some(ConeStep::BaseLerp { dst_val })
                }
            }
            "v_mac_f32" | "v_fmac_f32" => {
                let (a, b_reg) = (vreg(v.src.first())?, vreg(v.src.get(1))?);
                let dst_reg = dst?;
                let dst_val = inst.write(Reg::V(dst_reg))?;
                // Folded second row: e += t * f makes e = c - base.
                if let (Some((e, e_val, at)), Some(sub)) = (self.c_reg, self.sub)
                    && fresh(at)
                    && fresh(sub.at)
                    && sub.row == Row::Blend
                    && dst_reg == e
                    && inst.read(Reg::V(e)) == Some(e_val)
                    && (a == sub.t || b_reg == sub.t)
                    && inst.read(Reg::V(sub.t)) == Some(sub.t_val)
                {
                    self.sub = None;
                    self.c_reg = None;
                    self.diff_reg = Some((e, dst_val, age));
                    return Some(ConeStep::BlendLerp);
                }
                let (d, d_val, at) = self.diff_reg?;
                if !fresh(at)
                    || (a != d && b_reg != d)
                    || inst.read(Reg::V(d)) != Some(d_val)
                {
                    return None;
                }
                self.diff_reg = None;
                let base_old = inst.read(Reg::V(dst_reg)).or_else(|| self.base_for_blend.take());
                Some(ConeStep::Blend {
                    dst_val,
                    base_old,
                    block,
                    inst_idx,
                })
            }
            _ => None,
        }
    }
}

impl SunTrace {
    /// Scans `p` for the sun-cone penumbra width computation (`s_buffer_load` at
    /// offsets `0xb0`/`0xc0` + lerp/blend FMA sequences). Returns `None` if the
    /// program does not complete every cone computation it starts.
    pub(in crate::emit) fn of(p: &Program) -> Option<Self> {
        if p.blocks.is_empty() {
            return None;
        }
        let order = crate::ir::reverse_postorder(&p.blocks);
        // Pass 1: collect SSA value pairs loaded from constant-buffer offsets 0xb0 / 0xc0
        // and trivial scalar/vector register copies.
        let mut rows: HashMap<(Value, Value), Row> = HashMap::new();
        let mut scalar_copies: HashMap<Value, Value> = HashMap::new();
        let mut vec_copies: HashMap<Value, Value> = HashMap::new();
        for &b in &order {
            for inst in &p.blocks[b].insts {
                match (inst.name(), &inst.fields) {
                    (
                        "s_buffer_load_dwordx2" | "s_buffer_load_dwordx4",
                        Fields::Smem {
                            data: Some(Operand::Scalar { code, .. }),
                            offset,
                            ..
                        },
                    ) => {
                        let row = match *offset {
                            0xb0 => Some(Row::Base),
                            0xc0 => Some(Row::Blend),
                            _ => None,
                        };
                        if let Some(row) = row
                            && let (Some(v0), Some(v1)) = (
                                inst.write(Reg::S(*code)),
                                inst.write(Reg::S(code.wrapping_add(1))),
                            )
                        {
                            rows.insert((v0, v1), row);
                        }
                    }
                    (
                        "s_mov_b32",
                        Fields::Sop {
                            dst: Some(Operand::Scalar { code: d, dwords: 1 }),
                            src,
                            ..
                        },
                    ) if src.len() == 1 => {
                        if let Some(&Operand::Scalar { code: s, dwords: 1 }) = src.first()
                            && s != NULL
                            && let (Some(dv), Some(sv)) = (inst.write(Reg::S(*d)), inst.read(Reg::S(s)))
                        {
                            scalar_copies.insert(dv, sv);
                        }
                    }
                    (
                        "s_mov_b64",
                        Fields::Sop {
                            dst: Some(Operand::Scalar { code: d, dwords: 2 }),
                            src,
                            ..
                        },
                    ) if src.len() == 1 => {
                        if let Some(&Operand::Scalar { code: s, dwords: 2 }) = src.first()
                            && s != NULL
                        {
                            for k in 0..2u8 {
                                if let (Some(dv), Some(sv)) =
                                    (inst.write(Reg::S(d + k)), inst.read(Reg::S(s + k)))
                                {
                                    scalar_copies.insert(dv, sv);
                                }
                            }
                        }
                    }
                    ("v_mov_b32", Fields::Valu(v)) if plain_valu(v) && v.src.len() == 1 => {
                        if let (Some(d), Some(s)) = (vreg(v.dst.as_ref()), vreg(v.src.first()))
                            && let (Some(dv), Some(sv)) = (inst.write(Reg::V(d)), inst.read(Reg::V(s)))
                        {
                            vec_copies.insert(dv, sv);
                        }
                    }
                    _ => {}
                }
            }
        }
        if rows.is_empty() {
            return None;
        }
        // Pass 2: match the lerp/blend sequences along RPO.
        let mut matcher = Matcher::default();
        let mut prev_block: Option<usize> = None;
        let mut base_vals: HashSet<Value> = HashSet::new();
        let mut blend_lerps = 0usize;
        let mut blends: Vec<(Value, Option<Value>, usize, usize)> = Vec::new();
        for &b in &order {
            if let Some(prev) = prev_block
                && !p.blocks[prev].exit.successors().contains(&b)
            {
                matcher.reset_chain();
            }
            for (i, inst) in p.blocks[b].insts.iter().enumerate() {
                match matcher.feed(inst, b, i, &rows, &scalar_copies) {
                    Some(ConeStep::BaseLerp { dst_val }) => {
                        base_vals.insert(dst_val);
                    }
                    Some(ConeStep::BlendLerp) => {
                        blend_lerps += 1;
                    }
                    Some(ConeStep::Blend {
                        dst_val,
                        base_old,
                        block,
                        inst_idx,
                    }) => {
                        blends.push((dst_val, base_old, block, inst_idx));
                    }
                    None => {}
                }
            }
            prev_block = Some(b);
        }
        let bases = base_vals.len();
        if bases == 0 || bases != blend_lerps || bases != blends.len() {
            return None;
        }
        let mut cones = Vec::with_capacity(blends.len());
        for (blend_val, base_old, blend_block, blend_inst) in blends {
            let base_val = base_old
                .map(|v| unwrap_copy(&vec_copies, v))
                .filter(|v| base_vals.contains(v))?;
            cones.push(ConeSite {
                base_val,
                blend_val,
                blend_block,
                blend_inst,
            });
        }
        Some(Self { cones })
    }

    #[cfg(test)]
    pub(crate) fn cones(&self) -> &[ConeSite] {
        &self.cones
    }

    /// Finds the nearest SSA value holding the blended cone half-width that
    /// dominates instruction `(target_block, target_inst)`. Handles both direct
    /// dominance and diamond `if`-branch blends merged through a dominating `Phi`.
    pub(crate) fn cone_value_at(
        &self,
        p: &Program,
        target_block: usize,
        target_inst: usize,
    ) -> Option<Value> {
        if target_block >= p.blocks.len() {
            return None;
        }
        let order = crate::ir::reverse_postorder(&p.blocks);
        let mut rpo = vec![usize::MAX; p.blocks.len()];
        for (idx, &b) in order.iter().enumerate() {
            rpo[b] = idx;
        }
        if rpo[target_block] == usize::MAX {
            return None;
        }
        let idom = crate::ir::idoms(&p.blocks, &order, &rpo);
        let dom_inst = |def_b: usize, def_i: Option<usize>| -> bool {
            if def_b == target_block {
                def_i.is_none_or(|idx| idx < target_inst)
            } else {
                dominates(&idom, def_b, target_block)
            }
        };

        let mut best: Option<(Value, usize, usize)> = None;
        for cone in &self.cones {
            let candidate = if dom_inst(cone.blend_block, Some(cone.blend_inst)) {
                Some((cone.blend_val, cone.blend_block, cone.blend_inst + 1))
            } else {
                // Blend happened inside a conditional branch; locate the earliest
                // dominating Phi (or plain copy thereof) joining `base_val` and `blend_val`.
                let mut derived: HashSet<Value> = HashSet::from([cone.base_val, cone.blend_val]);
                let mut has_blend: HashSet<Value> = HashSet::from([cone.blend_val]);
                let mut merged: Vec<(Value, usize, Option<usize>)> = Vec::new();
                let mut changed = true;
                while changed {
                    changed = false;
                    for &b in &order {
                        for phi in &p.blocks[b].phis {
                            if derived.contains(&phi.value) {
                                continue;
                            }
                            let all_from = !phi.args.is_empty()
                                && phi.args.iter().all(|a| derived.contains(a));
                            if all_from {
                                derived.insert(phi.value);
                                if phi.args.iter().any(|a| has_blend.contains(a)) {
                                    has_blend.insert(phi.value);
                                    merged.push((phi.value, b, None));
                                }
                                changed = true;
                            }
                        }
                        for (i, inst) in p.blocks[b].insts.iter().enumerate() {
                            if inst.name() == "v_mov_b32"
                                && let Fields::Valu(v) = &inst.fields
                                && plain_valu(v)
                                && v.src.len() == 1
                                && let (Some(d), Some(s)) =
                                    (vreg(v.dst.as_ref()), vreg(v.src.first()))
                                && let (Some(dv), Some(sv)) =
                                    (inst.write(Reg::V(d)), inst.read(Reg::V(s)))
                                && derived.contains(&sv)
                                && derived.insert(dv)
                            {
                                if has_blend.contains(&sv) {
                                    has_blend.insert(dv);
                                    merged.push((dv, b, Some(i)));
                                }
                                changed = true;
                            }
                        }
                    }
                }
                merged
                    .into_iter()
                    .filter(|&(_, b, i_opt)| dom_inst(b, i_opt))
                    .min_by_key(|&(_, b, i_opt)| (rpo[b], i_opt.map_or(0, |i| i + 1)))
                    .map(|(v, b, i_opt)| (v, b, i_opt.map_or(0, |i| i + 1)))
            };
            if let Some((val, b, pos)) = candidate {
                let rank = (rpo[b], pos);
                if best.is_none_or(|(_, bb, bp)| rank > (rpo[bb], bp)) {
                    best = Some((val, b, pos));
                }
            }
        }
        best.map(|(v, _, _)| v)
    }
}

fn dominates(idom: &[usize], a: usize, mut b: usize) -> bool {
    if b >= idom.len() || idom[b] == usize::MAX {
        return false;
    }
    loop {
        if a == b {
            return true;
        }
        let parent = idom[b];
        if parent == b || parent == usize::MAX {
            return false;
        }
        b = parent;
    }
}

/// SSA handles/values captured at `Kind::Trace` (dominating the entire `Proceed` loop)
/// for a near sun-trace candidate-body site.
#[derive(Clone, Copy)]
pub(super) struct NearParams {
    pub width: V,
    pub table_base: V,
    pub records_stride: V,
    pub sampler: V,
}

/// Sun-alpha state stored on [`super::OpenQuery`] for an active sun-trace site.
#[derive(Clone, Copy)]
pub(super) enum SiteSunAlpha {
    Near(NearParams),
    Continuation,
}

/// A raw byte-addressable buffer handle paired with its alignment/base byte shift.
#[derive(Clone, Copy)]
struct RawView {
    handle: V,
    shift: V,
}

fn debug_note(hash: u64, site: u32, reason: &str) {
    eprintln!("RT-SUN-ALPHA {hash:016x} site {site}: {reason}");
}

impl<'a> Lower<'a> {
    /// Checks whether a candidate-body site at `(b, i)` qualifies for
    /// `VICTORY_SUN_ALPHA_RT=1`, capturing all dominating SSA inputs at `E`.
    /// Fails closed (with zero IR/shader mutations and a debug log) on any
    /// missing pattern, binding, or dominating value.
    pub(super) fn prepare_sun_alpha(
        &mut self,
        b: usize,
        i: usize,
        s: Synthetic,
    ) -> Option<SiteSunAlpha> {
        if !sun_alpha_rt() {
            return None;
        }
        if !sun_trace(program_id(&self.x.native.code)) {
            return None;
        }
        let hash = by_hash::current_hash();
        let Some(walk) = sites::sun_walk(s.site) else {
            debug_note(hash, s.site, "fail-closed: site is not in a near/continuation/far triple");
            return None;
        };
        let Some(trace) = SunTrace::of(self.x.p) else {
            debug_note(hash, s.site, "fail-closed: sun-cone penumbra width pattern not matched");
            return None;
        };
        // Verify required root bindings before mutating any Lower/Shader state.
        let user_first = self.user_first();
        let Some(table_param_idx) = self.x.native.layout.iter().position(|rp| {
            rp.root == RootType::Table
                && rp.user_data == 4
                && u32::from(rp.user_data) >= user_first
        }) else {
            debug_note(hash, s.site, "fail-closed: missing first descriptor table binding (s4)");
            return None;
        };
        if !self
            .x
            .native
            .layout
            .iter()
            .any(|rp| rp.root == RootType::ResourceHeap)
        {
            debug_note(hash, s.site, "fail-closed: missing ResourceHeap root binding");
            return None;
        }
        if walk == SunWalk::Continuation {
            let near_ok = s
                .site
                .checked_sub(1)
                .and_then(|near_site| self.ray_queries.get(&near_site))
                .is_some_and(|q| matches!(q.sun_alpha, Some(SiteSunAlpha::Near(_))));
            if !near_ok {
                debug_note(
                    hash,
                    s.site,
                    "fail-closed: continuation walk skipped because paired near site did not enable sun_alpha",
                );
                return None;
            }
            return Some(SiteSunAlpha::Continuation);
        }
        let Some(half_val) = trace.cone_value_at(self.x.p, b, i) else {
            debug_note(hash, s.site, "fail-closed: no dominating cone-width SSA value at trace site");
            return None;
        };
        if !matches!(self.vals.get(&half_val), Some(Val::I32(_))) {
            debug_note(hash, s.site, "fail-closed: cone-width SSA value has no lowered i32 value");
            return None;
        }
        let cmps = self.s.cmp_samplers;
        let existing_sampler = self
            .samplers
            .iter()
            .enumerate()
            .position(|(n, words)| *words == SAMPLER_WORDS && ((cmps >> n) & 1) == 0);
        if existing_sampler.is_none() && self.samplers.len() >= 64 {
            debug_note(hash, s.site, "fail-closed: immediate sampler limit (64) reached");
            return None;
        }

        // All preconditions verified: emit dominating setup instructions in E / entry.
        let Ok(half_bits) = self.i32_of(half_val) else {
            debug_note(hash, s.site, "fail-closed: could not read lowered cone-width value");
            return None;
        };
        let Val::I32(table_base) = self.user(table_param_idx, 0) else {
            debug_note(hash, s.site, "fail-closed: table base user-data dword unavailable");
            return None;
        };
        let table_rp = self.x.native.layout[table_param_idx];
        // Keep RECORDS and PALETTE as bounded SRV slots (not unbounded heap-bytes aliases)
        // so D3D12 hardware bounds-checking returns 0 past either buffer's end.
        self.slot_entries.insert((table_rp.slot, RECORDS / 32));
        self.slot_entries.insert((table_rp.slot, PALETTE / 32));

        let c = self.cur;
        let half_width = self.as_float(half_bits);
        let two = self.s.m.f32(2.0_f32.to_bits());
        let width = self.s.m.bin(c, Bin::Mul, two, half_width);

        // Always read `RECORDS` stride from `SLOT_STRIDES` (`t255`): this yields the
        // live structured-buffer stride and keeps `SLOT_STRIDES` live in `root_srvs`
        // so the host prepares all dynamic heap buffer views (`INDICES`, `VERTICES`).
        let entry = table_entry_word(&mut self.s, c, table_base, RECORDS);
        let slot = if self.packed_shifts {
            let mask = self.s.m.i32(TABLE_SLOT_MASK);
            self.s.m.bin(c, Bin::And, entry, mask)
        } else {
            entry
        };
        let raw_stride = stride_at(&mut self.s, c, slot);
        let stride_mask = self.s.m.i32(VIEW_STRIDE_BITS);
        let records_stride = self.s.m.bin(c, Bin::And, raw_stride, stride_mask);

        let sampler_idx = match existing_sampler {
            Some(n) => n,
            None => {
                let n = self.samplers.len();
                self.samplers.push(SAMPLER_WORDS);
                n
            }
        };
        let sampler = self.s.sampler_handle(self.s.entry, sampler_idx as u32);

        Some(SiteSunAlpha::Near(NearParams {
            width,
            table_base,
            records_stride,
            sampler,
        }))
    }
}

/// Reads one `i32` dword from host metadata root SRV `slot` at `byte` offset.
fn host_table_dword(s: &mut Shader, block: usize, slot: u8, byte: V) -> V {
    let h = s.root_srv_handle(slot);
    let iu = s.m.undef(s.t.i32);
    let mask = s.m.i8(1);
    let align = s.m.i32(4);
    let ret = s.m.named_struct("dx.types.ResRet.i32", vec![s.t.i32; 5]);
    let r = s.op(
        block,
        "rawBufferLoad.i32",
        Attr::ReadOnly,
        ret,
        139,
        &[h, byte, iu, mask, align],
    );
    s.m.extract(block, r, 0)
}

/// Reads the host table word from `SLOT_TABLES` (`t252`) for descriptor byte offset `k_val`
/// (a 32-byte-aligned offset within the descriptor table at `table_base`).
fn table_entry_word(s: &mut Shader, block: usize, table_base: V, k_val: u32) -> V {
    let five = s.m.i32(5);
    let two = s.m.i32(2);
    let base_idx = s.m.bin(block, Bin::LShr, table_base, five);
    let base_byte = s.m.bin(block, Bin::Shl, base_idx, two);
    let byte = if k_val == 0 {
        base_byte
    } else {
        let off = s.m.i32(k_val >> 3);
        s.m.bin(block, Bin::Add, base_byte, off)
    };
    host_table_dword(s, block, SLOT_TABLES, byte)
}

/// Reads the view alignment shift (0, 4, 8 or 12 bytes) from `SLOT_SHIFTS` (`t253`).
fn shift_at(s: &mut Shader, block: usize, index: V) -> V {
    let last = s.m.i32(SLOT_STRIDES_COUNT - 1);
    let slot = s.op(block, "binary.i32", Attr::ReadNone, s.t.i32, 40, &[index, last]);
    let two = s.m.i32(2);
    let byte = s.m.bin(block, Bin::Shl, slot, two);
    host_table_dword(s, block, SLOT_SHIFTS, byte)
}

/// Reads the element stride from `SLOT_STRIDES` (`t255`).
fn stride_at(s: &mut Shader, block: usize, index: V) -> V {
    let last = s.m.i32(SLOT_STRIDES_COUNT - 1);
    let slot = s.op(block, "binary.i32", Attr::ReadNone, s.t.i32, 40, &[index, last]);
    let two = s.m.i32(2);
    let byte = s.m.bin(block, Bin::Shl, slot, two);
    host_table_dword(s, block, SLOT_STRIDES, byte)
}

/// Resolves a raw `ByteAddressBuffer` view from a static descriptor-table offset (`PALETTE` / `RECORDS`),
/// handling both `BYTES_IN_HEAP` words and regular heap slots (with or without `packed_shifts`).
fn raw_view_from_table(
    s: &mut Shader,
    block: usize,
    table_base: V,
    k_val: u32,
    packed_shifts: bool,
) -> RawView {
    const PLACE_AT: u32 = BYTES_PLACE.trailing_zeros() - 2;
    let entry = table_entry_word(s, block, table_base, k_val);
    let zero = s.m.i32(0);
    let in_heap = s.m.cmp(block, pred::SLT, entry, zero);
    let heap_view = s.m.i32(heap_view_slot());
    let clean = if packed_shifts {
        let mask = s.m.i32(TABLE_SLOT_MASK);
        s.m.bin(block, Bin::And, entry, mask)
    } else {
        entry
    };
    let slot = s.m.select(block, in_heap, heap_view, clean);
    s.flags |= flags::RAW_BUFFERS;
    let handle = s.heap_handle(block, slot, false, false, (11, 0));

    let four = s.m.i32(4);
    let units = s.m.bin(block, Bin::Shl, entry, four);
    let at_shift = s.m.i32(PLACE_AT);
    let high = s.m.bin(block, Bin::LShr, entry, at_shift);
    let place_mask = s.m.i32(BYTES_PLACE >> PLACE_AT);
    let place = s.m.bin(block, Bin::And, high, place_mask);
    let heap_off = s.m.bin(block, Bin::Or, units, place);
    let shift = if packed_shifts {
        s.m.select(block, in_heap, heap_off, place)
    } else {
        let table_shift = shift_at(s, block, clean);
        s.m.select(block, in_heap, heap_off, table_shift)
    };
    RawView { handle, shift }
}

/// Masks a console heap-slot word to 27 bits and clamps it to `view_title_limit` (when set).
fn clamp_title_slot(s: &mut Shader, block: usize, slot_word: V) -> V {
    let mask = s.m.i32(0x07ff_ffff);
    let slot = s.m.bin(block, Bin::And, slot_word, mask);
    match view_title_limit() {
        0 => slot,
        limit => {
            let end = s.m.i32(limit);
            s.op(block, "binary.i32", Attr::ReadNone, s.t.i32, 40, &[slot, end])
        }
    }
}

/// Opens a non-uniform raw `ByteAddressBuffer` view from `ResourceDescriptorHeap` for a per-lane slot.
fn raw_view_from_heap(s: &mut Shader, block: usize, slot_word: V) -> RawView {
    let slot = clamp_title_slot(s, block, slot_word);
    s.flags |= flags::RAW_BUFFERS;
    let handle = s.heap_handle(block, slot, false, true, (11, 0));
    let shift = shift_at(s, block, slot);
    RawView { handle, shift }
}

/// Opens a non-uniform `Texture2D<float4>` SRV handle from `ResourceDescriptorHeap`.
fn tex2d_from_heap(s: &mut Shader, block: usize, slot_word: V) -> V {
    let slot = clamp_title_slot(s, block, slot_word);
    s.heap_handle(block, slot, false, true, (2, 0x409))
}

/// Loads one aligned 32-bit unsigned dword at byte `at + plus` from `view` (0 past end).
fn load_raw_u32(s: &mut Shader, block: usize, view: RawView, at: Option<V>, plus: u32) -> V {
    let off = match at {
        None => s.m.i32(plus & !3u32),
        Some(base) => {
            let sum = if plus == 0 {
                base
            } else {
                let k = s.m.i32(plus);
                s.m.bin(block, Bin::Add, base, k)
            };
            let mask = s.m.i32(!3u32);
            s.m.bin(block, Bin::And, sum, mask)
        }
    };
    let biased = s.m.bin(block, Bin::Add, off, view.shift);
    let addr = s.op(block, "binary.i32", Attr::ReadNone, s.t.i32, 39, &[off, biased]);
    let iu = s.m.undef(s.t.i32);
    let mask = s.m.i8(1);
    let align = s.m.i32(4);
    let ret = s.m.named_struct("dx.types.ResRet.i32", vec![s.t.i32; 5]);
    let r = s.op(
        block,
        "rawBufferLoad.i32",
        Attr::ReadOnly,
        ret,
        139,
        &[view.handle, addr, iu, mask, align],
    );
    s.m.extract(block, r, 0)
}

fn load_raw_f32(s: &mut Shader, block: usize, view: RawView, at: Option<V>, plus: u32) -> V {
    let word = load_raw_u32(s, block, view, at, plus);
    s.m.cast(block, Cast::Bitcast, word, s.t.f32)
}

fn fmad(s: &mut Shader, block: usize, a: V, b: V, c: V) -> V {
    s.op(block, "tertiary.f32", Attr::ReadNone, s.t.f32, 46, &[a, b, c])
}

/// Decodes a triangle's three vertex indices from a cluster-packed index buffer.
fn decode_corners(s: &mut Shader, block: usize, indices: RawView, primitive: V) -> [V; 3] {
    let w0 = load_raw_u32(s, block, indices, None, 0);
    let k4 = s.m.i32(4);
    let start = s.m.bin(block, Bin::Shl, w0, k4);
    let start_mask = s.m.i32(0x1f_fff0);
    let start = s.m.bin(block, Bin::And, start, start_mask);
    let k12 = s.m.i32(12);
    let start = s.m.bin(block, Bin::Or, start, k12);

    let k2 = s.m.i32(2);
    let prim_off = s.m.bin(block, Bin::Shl, primitive, k2);
    let packed_at = s.m.bin(block, Bin::Add, prim_off, start);
    let packed = load_raw_u32(s, block, indices, Some(packed_at), 0);

    let k17 = s.m.i32(17);
    let cluster = s.m.bin(block, Bin::LShr, packed, k17);
    let cluster_mask = s.m.i32(0x7ff0);
    let cluster = s.m.bin(block, Bin::And, cluster, cluster_mask);

    let high = load_raw_u32(s, block, indices, Some(cluster), 12);
    let low = load_raw_u32(s, block, indices, Some(cluster), 16);
    let high = s.m.bin(block, Bin::Shl, high, k2);
    let hi_mask = s.m.i32(0x1_0000);
    let high = s.m.bin(block, Bin::And, high, hi_mask);
    let lo_mask = s.m.i32(0xffff);
    let low = s.m.bin(block, Bin::And, low, lo_mask);
    let first = s.m.bin(block, Bin::Or, high, low);
    let k1 = s.m.i32(1);
    let first = s.m.bin(block, Bin::Shl, first, k1);

    let v_base = load_raw_u32(s, block, indices, None, 4);
    let v_base = s.m.bin(block, Bin::Shl, v_base, k2);
    let v_off = s.m.bin(block, Bin::Add, v_base, start);
    let v_off = s.m.bin(block, Bin::Add, v_off, first);

    let off_mask = s.m.i32(0xfe);
    let k3 = s.m.i32(3);
    [(Bin::Shl, 1u32), (Bin::LShr, 6), (Bin::LShr, 13)].map(|(op, by)| {
        let sh = s.m.i32(by);
        let offset = s.m.bin(block, op, packed, sh);
        let offset = s.m.bin(block, Bin::And, offset, off_mask);
        let at = s.m.bin(block, Bin::Add, v_off, offset);
        let both = load_raw_u32(s, block, indices, Some(at), 0);
        let half = s.m.bin(block, Bin::And, at, k2);
        let half = s.m.bin(block, Bin::Shl, half, k3);
        let index = s.m.bin(block, Bin::LShr, both, half);
        s.m.bin(block, Bin::And, index, lo_mask)
    })
}

/// Byte offset of `vertex` within the vertex stream described by `description`.
fn vertex_offset(s: &mut Shader, block: usize, description: V, vertex: V) -> V {
    let k3 = s.m.i32(3);
    let stride = s.m.bin(block, Bin::LShr, description, k3);
    let stride_mask = s.m.i32(60);
    let stride = s.m.bin(block, Bin::And, stride, stride_mask);
    let k7 = s.m.i32(7);
    let start = s.m.bin(block, Bin::LShr, description, k7);
    let start_mask = s.m.i32(0x1ff_fffc);
    let start = s.m.bin(block, Bin::And, start, start_mask);
    let at = s.m.bin(block, Bin::Mul, vertex, stride);
    s.m.bin(block, Bin::Add, at, start)
}

/// Fetches and barycentrically interpolates a UV stream (two `f32`s or scaled `snorm2x16`).
fn load_and_interp_uv(
    s: &mut Shader,
    block: usize,
    vertices: RawView,
    stream: u32,
    corners: [V; 3],
    weights: [V; 3],
) -> [V; 2] {
    let description = load_raw_u32(s, block, vertices, None, stream);
    let fmt_mask = s.m.i32(15);
    let format = s.m.bin(block, Bin::And, description, fmt_mask);
    let k2 = s.m.i32(2);
    let is_floats = s.m.cmp(block, pred::EQ, format, k2);
    let scale = load_raw_f32(s, block, vertices, None, UV_SCALE);

    let k16 = s.m.i32(16);
    let norm = s.m.f32(32767.0_f32.to_bits());
    let neg_one = s.m.f32((-1.0_f32).to_bits());

    let uv: [[V; 2]; 3] = corners.map(|vertex| {
        let at = vertex_offset(s, block, description, vertex);
        let w0 = load_raw_u32(s, block, vertices, Some(at), 0);
        let w1 = load_raw_u32(s, block, vertices, Some(at), 4);
        // Unpack signed 16-bit normalised pair (low half, high half) clamped to [-1, 1].
        let lo_shl = s.m.bin(block, Bin::Shl, w0, k16);
        let lo_i = s.m.bin(block, Bin::AShr, lo_shl, k16);
        let hi_i = s.m.bin(block, Bin::AShr, w0, k16);
        let packed = [lo_i, hi_i].map(|half_i| {
            let hf = s.m.cast(block, Cast::SiToFp, half_i, s.t.f32);
            let div = s.m.bin(block, Bin::SDiv, hf, norm);
            s.op(block, "binary.f32", Attr::ReadNone, s.t.f32, 35, &[div, neg_one])
        });
        let raw_words = [w0, w1];
        [0usize, 1].map(|k| {
            let own = s.m.cast(block, Cast::Bitcast, raw_words[k], s.t.f32);
            let scaled = s.m.bin(block, Bin::Mul, scale, packed[k]);
            s.m.select(block, is_floats, own, scaled)
        })
    });

    [0usize, 1].map(|k| {
        let sum = s.m.bin(block, Bin::Mul, weights[0], uv[0][k]);
        let sum = fmad(s, block, weights[1], uv[1][k], sum);
        fmad(s, block, weights[2], uv[2][k], sum)
    })
}

/// Byte offset of the palette layer named by `vertex` (one of 64, 16 bytes each).
fn load_vertex_layer(s: &mut Shader, block: usize, vertices: RawView, vertex: V) -> V {
    let description = load_raw_u32(s, block, vertices, None, LAYER_STREAM);
    let at = vertex_offset(s, block, description, vertex);
    let word = load_raw_u32(s, block, vertices, Some(at), 0);
    let k8 = s.m.i32(8);
    let shifted = s.m.bin(block, Bin::LShr, word, k8);
    let mask = s.m.i32(0xff);
    let byte = s.m.bin(block, Bin::And, shifted, mask);
    let mut layer = s.m.cast(block, Cast::UiToFp, byte, s.t.f32);
    for factor in [1.0_f32 / 255.0_f32, 63.0_f32] {
        let k = s.m.f32(factor.to_bits());
        layer = s.m.bin(block, Bin::Mul, k, layer);
    }
    let idx = s.m.cast(block, Cast::FpToUi, layer, s.t.i32);
    let k4 = s.m.i32(4);
    s.m.bin(block, Bin::Shl, idx, k4)
}

/// Mip level from the sun cone's width at hit distance `t`, capped so the
/// sampled mip is never smaller than 64 texels on its shortest side.
fn compute_cone_lod(s: &mut Shader, block: usize, tex: V, width: V, t: V) -> V {
    let i32t = s.t.i32;
    let f32t = s.t.f32;
    let dims_ty = s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
    let zero_i = s.m.i32(0);
    let dims = s.op(block, "getDimensions", Attr::ReadOnly, dims_ty, 72, &[tex, zero_i]);
    let w = s.m.extract(block, dims, 0);
    let h = s.m.extract(block, dims, 1);
    let side_u = s.op(block, "binary.i32", Attr::ReadNone, i32t, 40, &[w, h]);
    let side = s.m.cast(block, Cast::UiToFp, side_u, f32t);

    let two = s.m.f32(2.0_f32.to_bits());
    let across = s.m.bin(block, Bin::Mul, width, t);
    let across = s.m.bin(block, Bin::Mul, two, across);
    let zero_f = s.m.f32(0);

    let levels = [(across, 7.0_f32), (side, -6.0_f32)].map(|(texels, bias)| {
        let bias = s.m.f32(bias.to_bits());
        // dx.op.unary.f32 opcode 23 = Log (base-2).
        let level = s.op(block, "unary.f32", Attr::ReadNone, f32t, 23, &[texels]);
        let level = s.m.bin(block, Bin::Add, level, bias);
        // dx.op.binary.f32 opcode 35 = FMax.
        s.op(block, "binary.f32", Attr::ReadNone, f32t, 35, &[zero_f, level])
    });
    // dx.op.binary.f32 opcode 36 = FMin.
    s.op(block, "binary.f32", Attr::ReadNone, f32t, 36, &levels)
}

/// Samples channel W (alpha) of a 2D texture at explicit mip level `lod`.
fn sample_alpha(s: &mut Shader, block: usize, tex: V, sampler: V, uv: [V; 2], lod: V) -> V {
    let fu = s.m.undef(s.t.f32);
    let iu = s.m.undef(s.t.i32);
    let zero = s.m.i32(0);
    let res = s.op(
        block,
        "sampleLevel.f32",
        Attr::ReadOnly,
        s.t.res_ret,
        62,
        &[tex, sampler, uv[0], uv[1], fu, fu, zero, zero, iu, lod],
    );
    s.m.extract(block, res, 3)
}

/// Emits the PS5-Pro-style alpha test inside a near sun-trace candidate callback,
/// starting from unterminated `entry_blk` and returning `(exit_blk, commit_i1)`.
///
/// Where `CHOICE & 0x30 != 0`, `xbox_commit` is preserved unchanged. Otherwise
/// the candidate is tested against `FLAGS & 0x3c000 == 0`, its interpolated UV0
/// alpha texture against `THRESHOLD`, and (when `FLAGS & (1 << 18)` is set) its
/// second UV palette layer against `0.125`.
pub(super) fn emit_sun_alpha_test(
    s: &mut Shader,
    entry_blk: usize,
    rq: V,
    xbox_commit: V,
    params: NearParams,
    packed_shifts: bool,
) -> (usize, V) {
    let (i1, i32t, f32t) = (s.t.i1, s.t.i32, s.t.f32);
    let zero_i = s.m.i32(0);
    let fls = s.m.bool(false);

    // Candidate getters in `entry_blk` (dominate all nested blocks below).
    let contribution = s.op(entry_blk, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, 214, &[rq]);
    let geometry = s.op(entry_blk, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, 203, &[rq]);
    let primitive = s.op(entry_blk, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, 204, &[rq]);
    let c0 = s.m.i8(0);
    let c1 = s.m.i8(1);
    let b1 = s.op(entry_blk, "rayQuery_StateVector.f32", Attr::ReadOnly, f32t, 193, &[rq, c0]);
    let b2 = s.op(entry_blk, "rayQuery_StateVector.f32", Attr::ReadOnly, f32t, 193, &[rq, c1]);
    let t = s.op(entry_blk, "rayQuery_StateScalar.f32", Attr::ReadOnly, f32t, 199, &[rq]);

    let records = raw_view_from_table(s, entry_blk, params.table_base, RECORDS, packed_shifts);

    // CHOICE is read with every bit of `contribution`; the rest of the record masks to 14 bits.
    let own_idx = s.m.bin(entry_blk, Bin::Add, geometry, contribution);
    let own_off = s.m.bin(entry_blk, Bin::Mul, own_idx, params.records_stride);
    let choice = load_raw_u32(s, entry_blk, records, Some(own_off), CHOICE);
    let choice_mask = s.m.i32(0x30);
    let choice_bits = s.m.bin(entry_blk, Bin::And, choice, choice_mask);
    let open = s.m.cmp(entry_blk, pred::EQ, choice_bits, zero_i);

    let open_blk = s.m.new_block();
    let tested_blk = s.m.new_block();
    let layer2_blk = s.m.new_block();
    let tested_join = s.m.new_block();
    let open_join = s.m.new_block();
    let exit_blk = s.m.new_block();

    s.m.terminate(entry_blk, Term::CondBr(open, open_blk, exit_blk));

    // `open_blk`: CHOICE & 0x30 == 0 -> default reject unless FLAGS & 0x3c000 == 0 passes alpha test.
    let contrib_mask = s.m.i32(0x3fff);
    let contrib14 = s.m.bin(open_blk, Bin::And, contribution, contrib_mask);
    let rec_idx = s.m.bin(open_blk, Bin::Add, geometry, contrib14);
    let rec_off = s.m.bin(open_blk, Bin::Mul, rec_idx, params.records_stride);
    let flags_word = load_raw_u32(s, open_blk, records, Some(rec_off), FLAGS);
    let flags_mask = s.m.i32(0x3c000);
    let flags_bits = s.m.bin(open_blk, Bin::And, flags_word, flags_mask);
    let tested = s.m.cmp(open_blk, pred::EQ, flags_bits, zero_i);
    s.m.terminate(open_blk, Term::CondBr(tested, tested_blk, open_join));

    // `tested_blk`: fetch indices/vertices, interpolate UV0, compute cone LOD, sample alpha1.
    let indices_slot = load_raw_u32(s, tested_blk, records, Some(rec_off), INDICES);
    let vertices_slot = load_raw_u32(s, tested_blk, records, Some(rec_off), VERTICES);
    let indices = raw_view_from_heap(s, tested_blk, indices_slot);
    let vertices = raw_view_from_heap(s, tested_blk, vertices_slot);

    let mut corners = decode_corners(s, tested_blk, indices, primitive);
    let choice2 = load_raw_u32(s, tested_blk, records, Some(rec_off), CHOICE);
    let swap_mask = s.m.i32(0x40);
    let swap_bits = s.m.bin(tested_blk, Bin::And, choice2, swap_mask);
    let kept = s.m.cmp(tested_blk, pred::EQ, swap_bits, zero_i);
    let [first_c, _, last_c] = corners;
    corners[0] = s.m.select(tested_blk, kept, first_c, last_c);
    corners[2] = s.m.select(tested_blk, kept, last_c, first_c);

    let one_f = s.m.f32(1.0_f32.to_bits());
    let rest = s.m.bin(tested_blk, Bin::Sub, one_f, b1);
    let w0 = s.m.bin(tested_blk, Bin::Sub, rest, b2);
    let weights = [w0, b1, b2];

    let uv0 = load_and_interp_uv(s, tested_blk, vertices, UV_STREAMS[0], corners, weights);
    let [su, sv, ou, ov] =
        UV_SCALE_OFFSET.map(|at| load_raw_f32(s, tested_blk, records, Some(rec_off), at));
    let at0 = [
        fmad(s, tested_blk, su, uv0[0], ou),
        fmad(s, tested_blk, sv, uv0[1], ov),
    ];

    let tex1_slot = load_raw_u32(s, tested_blk, records, Some(rec_off), TEXTURE);
    let tex1 = tex2d_from_heap(s, tested_blk, tex1_slot);
    let lod = compute_cone_lod(s, tested_blk, tex1, params.width, t);
    let alpha1 = sample_alpha(s, tested_blk, tex1, params.sampler, at0, lod);
    let threshold1 = load_raw_f32(s, tested_blk, records, Some(rec_off), THRESHOLD);
    let passes1 = s.m.cmp(tested_blk, pred::OLE, threshold1, alpha1);

    let layer2_mask = s.m.i32(1 << 18);
    let layer2_bit = s.m.bin(tested_blk, Bin::And, flags_word, layer2_mask);
    let has_layer2 = s.m.cmp(tested_blk, pred::NE, layer2_bit, zero_i);
    let need_layer2 = s.m.bin(tested_blk, Bin::And, passes1, has_layer2);
    s.m.terminate(tested_blk, Term::CondBr(need_layer2, layer2_blk, tested_join));

    // `layer2_blk`: secondary UV layer from palette against threshold 0.125.
    let palette = raw_view_from_table(s, layer2_blk, params.table_base, PALETTE, packed_shifts);
    let layers = load_raw_u32(s, layer2_blk, records, Some(rec_off), LAYERS);
    let layer = load_vertex_layer(s, layer2_blk, vertices, corners[0]);
    let block_off = s.m.bin(layer2_blk, Bin::Add, layers, layer);
    let uv1 = load_and_interp_uv(s, layer2_blk, vertices, UV_STREAMS[1], corners, weights);
    let at1 = PALETTE_UV_ROWS.map(|row| {
        let x = load_raw_f32(s, layer2_blk, palette, Some(block_off), row);
        let y = load_raw_f32(s, layer2_blk, palette, Some(block_off), row + 4);
        let offset = load_raw_f32(s, layer2_blk, palette, Some(block_off), row + 8);
        let along = fmad(s, layer2_blk, y, uv1[1], offset);
        fmad(s, layer2_blk, x, uv1[0], along)
    });
    let tex2_slot = load_raw_u32(s, layer2_blk, palette, Some(block_off), PALETTE_TEXTURE);
    let tex2 = tex2d_from_heap(s, layer2_blk, tex2_slot);
    let alpha2 = sample_alpha(s, layer2_blk, tex2, params.sampler, at1, lod);
    let threshold2 = s.m.f32(0.125_f32.to_bits());
    let passes2 = s.m.cmp(layer2_blk, pred::OLE, threshold2, alpha2);
    s.m.terminate(layer2_blk, Term::Br(tested_join));

    // `tested_join`: merges layer 1 and optional layer 2 results.
    let tested_res = s.m.phi(tested_join, i1);
    s.m.set_phi(tested_res, vec![(passes1, tested_blk), (passes2, layer2_blk)]);
    s.m.terminate(tested_join, Term::Br(open_join));

    // `open_join`: merges rejected-by-flags (`false`) and alpha-tested result.
    let open_res = s.m.phi(open_join, i1);
    s.m.set_phi(open_res, vec![(fls, open_blk), (tested_res, tested_join)]);
    s.m.terminate(open_join, Term::Br(exit_blk));

    // `exit_blk`: keeps Xbox decision where CHOICE & 0x30 != 0, else alpha-test result.
    let final_commit = s.m.phi(exit_blk, i1);
    s.m.set_phi(final_commit, vec![(xbox_commit, entry_blk), (open_res, open_join)]);
    (exit_blk, final_commit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit::lower::int_image_load_tests::dxil_names;
    use crate::emit::sites::{Body, Commit, SLOT_RTAS, Tmin};
    use crate::emit::validator::Validator;

    const S_ENDPGM: u32 = 0xBF81_0000;

    fn words_to_bytes(words: &[u32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(words.len() * 4);
        for &w in words {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    }

    const fn s_buffer_load_x2(dst: u8, base: u8, offset: u32) -> [u32; 2] {
        [
            0x3D << 26 | 0x09 << 18 | (dst as u32) << 6 | ((base as u32) >> 1),
            125 << 25 | (offset & 0x1F_FFFF),
        ]
    }

    const fn s_buffer_load_x4(dst: u8, base: u8, offset: u32) -> [u32; 2] {
        [
            0x3D << 26 | 0x0A << 18 | (dst as u32) << 6 | ((base as u32) >> 1),
            125 << 25 | (offset & 0x1F_FFFF),
        ]
    }

    const fn vop2(op: u8, vdst: u8, vsrc1: u8, src0: u16) -> u32 {
        (op as u32) << 25 | (vdst as u32) << 17 | (vsrc1 as u32) << 9 | (src0 as u32 & 0x1FF)
    }

    const fn vop3(op: u16, vdst: u8, src0: u16, src1: u16, src2: u16) -> [u32; 2] {
        [
            0x35 << 26 | (op as u32 & 0x3FF) << 16 | vdst as u32,
            (src2 as u32 & 0x1FF) << 18 | (src1 as u32 & 0x1FF) << 9 | (src0 as u32 & 0x1FF),
        ]
    }

    const fn s_cmp_eq_u32(src0: u8, src1: u8) -> u32 {
        0xBF00_0000 | 0x06 << 16 | (src1 as u32) << 8 | src0 as u32
    }

    const fn s_cbranch_scc0(rel_dwords: i16) -> u32 {
        0xBF80_0000 | 0x04 << 16 | (rel_dwords as u16 as u32)
    }

    fn dummy_site(with_body: bool) -> Site {
        Site {
            entry: 0,
            exit: 0,
            test: 0,
            bottom: None,
            ray: [0; 7],
            view: 0,
            roots: &[],
            flags: 0,
            lane_flags: None,
            mask: 0xFF,
            tmin: Tmin::Const(0.0),
            outputs: &[],
            loads: &[],
            body: with_body.then_some(Body {
                c: 0,
                j: 0,
                decision: 0,
                commit: Commit::Eq(u32::MAX),
                candidates: &[],
                loads: &[],
                scalars: &[],
            }),
            group: &[],
        }
    }

    #[test]
    fn sun_alpha_rt_switch_parses_opt_in_values_and_defaults_off() {
        for off in [None, Some(""), Some("0"), Some("false"), Some("off"), Some("no"), Some("maybe")] {
            assert!(!parse_sun_alpha_rt(off), "expected OFF for {off:?}");
        }
        for on in ["1", " 1 ", "on", "ON", "true", "True", "yes", " YES "] {
            assert!(parse_sun_alpha_rt(Some(on)), "expected ON for {on:?}");
        }
    }

    #[test]
    fn switches_table_contains_sun_alpha_rt_in_sorted_order() {
        assert!(
            crate::SWITCHES.contains(&"VICTORY_SUN_ALPHA_RT"),
            "VICTORY_SUN_ALPHA_RT must be registered in victory_shader::SWITCHES"
        );
        for pair in crate::SWITCHES.windows(2) {
            assert!(
                pair[0] < pair[1],
                "victory_shader::SWITCHES is not strictly sorted at {:?} >= {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn sun_trace_identifies_near_programs_and_classifies_triples() {
        assert_eq!(SUN_TRACE_IDS.len(), 10);
        for &id in &SUN_TRACE_IDS {
            assert!(sun_trace(id), "expected {id:#010x} to be a sun-trace ID");
        }
        assert!(!sun_trace(0));
        assert!(!sun_trace(0xffff_ffff));
        assert!(!sun_trace(0xf080_b0cf));
        // Standard 32-bit FNV-1a empty digest.
        assert_eq!(program_id(&[]), 0x811c_9dc5);

        // Valid 6-site (2 triples) near/continuation/far layout.
        let six = [
            dummy_site(true),
            dummy_site(true),
            dummy_site(false),
            dummy_site(true),
            dummy_site(true),
            dummy_site(false),
        ];
        assert_eq!(classify_sun_walk(&six, 0), Some(SunWalk::Near));
        assert_eq!(classify_sun_walk(&six, 1), Some(SunWalk::Continuation));
        assert_eq!(classify_sun_walk(&six, 2), None);
        assert_eq!(classify_sun_walk(&six, 3), Some(SunWalk::Near));
        assert_eq!(classify_sun_walk(&six, 4), Some(SunWalk::Continuation));
        assert_eq!(classify_sun_walk(&six, 5), None);
        assert_eq!(classify_sun_walk(&six, 6), None);

        // Non-triples and mismatched body shapes fail closed.
        let two = [dummy_site(true), dummy_site(true)];
        assert_eq!(classify_sun_walk(&two, 0), None);
        let bad_far = [dummy_site(true), dummy_site(true), dummy_site(true)];
        assert_eq!(classify_sun_walk(&bad_far, 0), None);
        let bad_near = [dummy_site(false), dummy_site(true), dummy_site(false)];
        assert_eq!(classify_sun_walk(&bad_near, 0), None);
    }

    #[test]
    fn cone_matcher_matches_form1_straight_line_and_dominates_later_site() {
        // Form 1:
        //   s_buffer_load_dwordx4 s[8:11], s[0:3], 0xb0
        //   s_buffer_load_dwordx4 s[12:15], s[0:3], 0xc0
        //   v_sub_f32 v2, s8, s9
        //   v_fma_f32 v3, v10, v2, s9       -> base
        //   v_sub_f32 v4, s12, s13
        //   v_fma_f32 v5, v11, v4, s13      -> c
        //   v_sub_f32 v6, v5, v3            -> d = c - base
        //   v_fmac_f32 v3, v12, v6          -> blended in v3
        //   v_add_f32 v0, v3, v1            -> consumer / site marker
        //   s_endpgm
        let mut words = Vec::new();
        words.extend_from_slice(&s_buffer_load_x4(8, 0, 0xb0));
        words.extend_from_slice(&s_buffer_load_x4(12, 0, 0xc0));
        words.extend_from_slice(&vop3(0x104, 2, 8, 9, 0));
        words.extend_from_slice(&vop3(0x14b, 3, 256 + 10, 256 + 2, 9));
        words.extend_from_slice(&vop3(0x104, 4, 12, 13, 0));
        words.extend_from_slice(&vop3(0x14b, 5, 256 + 11, 256 + 4, 13));
        words.push(vop2(0x04, 6, 3, 256 + 5));
        words.push(vop2(0x2b, 3, 6, 256 + 12));
        words.push(vop2(0x03, 0, 1, 256 + 3));
        words.push(S_ENDPGM);

        let p = crate::ir::build(&words_to_bytes(&words), false, 16).unwrap();
        let trace = SunTrace::of(&p).expect("Form 1 cone pattern should match");
        assert_eq!(trace.cones().len(), 1);
        let cone = trace.cones()[0];
        let last_idx = p.blocks[0].insts.len() - 1;
        assert_eq!(trace.cone_value_at(&p, 0, last_idx), Some(cone.blend_val));
        // Before the blend instruction itself: must fail closed.
        assert_eq!(trace.cone_value_at(&p, 0, cone.blend_inst), None);
    }

    #[test]
    fn cone_matcher_matches_form2_folded_blend_inside_conditional_branch() {
        // Block 0:
        //   s_buffer_load_dwordx2 s[8:9], s[0:3], 0xb0
        //   s_buffer_load_dwordx2 s[10:11], s[0:3], 0xc0
        //   v_sub_f32 v2, s8, s9
        //   v_mad_f32 v3, v2, v10, s9        -> base in v3
        //   s_cmp_eq_u32 s4, s5
        //   s_cbranch_scc0 +5 (skip 5 dwords of Block 1 -> Block 2)
        // Block 1 (5 dwords = 2 + 1 + 1 + 1):
        //   v_sub_f32 v4, s10, s11           (2 dwords, VOP3)
        //   v_sub_f32 v5, s11, v3            (1 dword, VOP2: e = s11 - base)
        //   v_fmac_f32 v5, v4, v11           (1 dword, VOP2: e += t * f)
        //   v_mac_f32 v3, v5, v12            (1 dword, VOP2: base += e * g)
        // Block 2 (join):
        //   v_add_f32 v0, v3, v1             (reads Phi of v3!)
        //   s_endpgm
        let mut words = Vec::new();
        words.extend_from_slice(&s_buffer_load_x2(8, 0, 0xb0));
        words.extend_from_slice(&s_buffer_load_x2(10, 0, 0xc0));
        words.extend_from_slice(&vop3(0x104, 2, 8, 9, 0));
        words.extend_from_slice(&vop3(0x141, 3, 256 + 2, 256 + 10, 9));
        words.push(s_cmp_eq_u32(4, 5));
        words.push(s_cbranch_scc0(5));
        words.extend_from_slice(&vop3(0x104, 4, 10, 11, 0));
        words.push(vop2(0x04, 5, 3, 11));
        words.push(vop2(0x2b, 5, 11, 256 + 4));
        words.push(vop2(0x1f, 3, 12, 256 + 5));
        words.push(vop2(0x03, 0, 1, 256 + 3));
        words.push(S_ENDPGM);

        let p = crate::ir::build(&words_to_bytes(&words), false, 16).unwrap();
        assert_eq!(p.blocks.len(), 3, "expected diamond CFG of 3 blocks");
        let trace = SunTrace::of(&p).expect("Form 2 folded branch cone pattern should match");
        assert_eq!(trace.cones().len(), 1);
        let join = 2usize;
        let phi_val = p.blocks[join]
            .phis
            .iter()
            .find(|ph| ph.reg == Reg::V(3))
            .expect("join block should hold Phi for v3")
            .value;
        assert_eq!(trace.cone_value_at(&p, join, 0), Some(phi_val));
    }

    #[test]
    fn cone_matcher_fails_closed_on_missing_row_incomplete_blend_or_gap() {
        // Case 1: missing 0xc0 row -> None.
        let mut missing_row = Vec::new();
        missing_row.extend_from_slice(&s_buffer_load_x4(8, 0, 0xb0));
        missing_row.extend_from_slice(&vop3(0x104, 2, 8, 9, 0));
        missing_row.extend_from_slice(&vop3(0x14b, 3, 256 + 10, 256 + 2, 9));
        missing_row.push(S_ENDPGM);
        let p1 = crate::ir::build(&words_to_bytes(&missing_row), false, 16).unwrap();
        assert!(SunTrace::of(&p1).is_none());

        // Case 2: base + blend lerp without final blend -> None.
        let mut no_blend = Vec::new();
        no_blend.extend_from_slice(&s_buffer_load_x4(8, 0, 0xb0));
        no_blend.extend_from_slice(&s_buffer_load_x4(12, 0, 0xc0));
        no_blend.extend_from_slice(&vop3(0x104, 2, 8, 9, 0));
        no_blend.extend_from_slice(&vop3(0x14b, 3, 256 + 10, 256 + 2, 9));
        no_blend.extend_from_slice(&vop3(0x104, 4, 12, 13, 0));
        no_blend.extend_from_slice(&vop3(0x14b, 5, 256 + 11, 256 + 4, 13));
        no_blend.push(S_ENDPGM);
        let p2 = crate::ir::build(&words_to_bytes(&no_blend), false, 16).unwrap();
        assert!(SunTrace::of(&p2).is_none());

        // Case 3: gap larger than WINDOW (8) between v_sub_f32 and v_fma_f32 -> None.
        let mut wide_gap = Vec::new();
        wide_gap.extend_from_slice(&s_buffer_load_x4(8, 0, 0xb0));
        wide_gap.extend_from_slice(&s_buffer_load_x4(12, 0, 0xc0));
        wide_gap.extend_from_slice(&vop3(0x104, 2, 8, 9, 0));
        for _ in 0..9 {
            wide_gap.push(vop2(0x03, 14, 14, 256 + 15));
        }
        wide_gap.extend_from_slice(&vop3(0x14b, 3, 256 + 10, 256 + 2, 9));
        wide_gap.extend_from_slice(&vop3(0x104, 4, 12, 13, 0));
        wide_gap.extend_from_slice(&vop3(0x14b, 5, 256 + 11, 256 + 4, 13));
        wide_gap.push(vop2(0x04, 6, 3, 256 + 5));
        wide_gap.push(vop2(0x2b, 3, 6, 256 + 12));
        wide_gap.push(S_ENDPGM);
        let p3 = crate::ir::build(&words_to_bytes(&wide_gap), false, 16).unwrap();
        assert!(SunTrace::of(&p3).is_none());

        // Case 4: clamped v_fma_f32 (bit 15 of VOP3 w0) fails plain_valu -> None.
        let mut clamped = Vec::new();
        clamped.extend_from_slice(&s_buffer_load_x4(8, 0, 0xb0));
        clamped.extend_from_slice(&s_buffer_load_x4(12, 0, 0xc0));
        clamped.extend_from_slice(&vop3(0x104, 2, 8, 9, 0));
        let mut fma_clamp = vop3(0x14b, 3, 256 + 10, 256 + 2, 9);
        fma_clamp[0] |= 1 << 15;
        clamped.extend_from_slice(&fma_clamp);
        clamped.extend_from_slice(&vop3(0x104, 4, 12, 13, 0));
        clamped.extend_from_slice(&vop3(0x14b, 5, 256 + 11, 256 + 4, 13));
        clamped.push(vop2(0x04, 6, 3, 256 + 5));
        clamped.push(vop2(0x2b, 3, 6, 256 + 12));
        clamped.push(S_ENDPGM);
        let p4 = crate::ir::build(&words_to_bytes(&clamped), false, 16).unwrap();
        assert!(SunTrace::of(&p4).is_none());
    }

    #[test]
    fn sun_alpha_candidate_block_emits_valid_dxil() {
        for packed_shifts in [false, true] {
            let mut s = Shader::new(false);
            s.threads = Some([64, 1, 1]);
            s.samplers = 1;
            s.user_data = 4;
            let entry = s.entry;
            let (i1, i32t, f32t, void) = (s.t.i1, s.t.i32, s.t.f32, s.t.void);

            let ud = s.user_data_handle();
            let row0 = s.m.i32(0);
            let cbuf = s.op(entry, "cbufferLoadLegacy.i32", Attr::ReadOnly, s.t.cbuf_ret, 59, &[ud, row0]);
            let table_base = s.m.extract(entry, cbuf, 0);
            let width_bits = s.m.extract(entry, cbuf, 1);
            let width = s.m.cast(entry, Cast::Bitcast, width_bits, f32t);
            let xbox_word = s.m.extract(entry, cbuf, 3);
            let zero_i = s.m.i32(0);
            let xbox_commit = s.m.cmp(entry, pred::NE, xbox_word, zero_i);
            let rec_entry = table_entry_word(&mut s, entry, table_base, RECORDS);
            let rec_slot = if packed_shifts {
                let mask = s.m.i32(TABLE_SLOT_MASK);
                s.m.bin(entry, Bin::And, rec_entry, mask)
            } else {
                rec_entry
            };
            let raw_stride = stride_at(&mut s, entry, rec_slot);
            let stride_mask = s.m.i32(VIEW_STRIDE_BITS);
            let records_stride = s.m.bin(entry, Bin::And, raw_stride, stride_mask);

            let sampler = s.sampler_handle(entry, 0);
            let rtas = s.rtas_handle(SLOT_RTAS);
            let out_uav = s.root_uav_handle(0);
            let flags_v = s.m.i32(0x2 | 0x200); // FORCE_NON_OPAQUE | SKIP_PROCEDURAL_PRIMITIVES
            let mask_v = s.m.i32(0x58);
            let zero_f = s.m.f32(0);
            let one_f = s.m.f32(1.0_f32.to_bits());
            let tmax = s.m.f32(100.0_f32.to_bits());

            let rq = s.op(entry, "allocateRayQuery", Attr::NoUnwind, i32t, 178, &[flags_v]);
            s.op(
                entry,
                "rayQuery_TraceRayInline",
                Attr::NoUnwind,
                void,
                179,
                &[rq, rtas, flags_v, mask_v, zero_f, zero_f, zero_f, zero_f, zero_f, zero_f, one_f, tmax],
            );
            let walk = s.m.new_block();
            let cand = s.m.new_block();
            let done = s.m.new_block();
            s.m.terminate(entry, Term::Br(walk));

            let more = s.op(walk, "rayQuery_Proceed.i1", Attr::NoUnwind, i1, 180, &[rq]);
            s.m.terminate(walk, Term::CondBr(more, cand, done));

            let params = NearParams {
                width,
                table_base,
                records_stride,
                sampler,
            };
            let (after, commit) = emit_sun_alpha_test(&mut s, cand, rq, xbox_commit, params, packed_shifts);
            let do_commit = s.m.new_block();
            let latch = s.m.new_block();
            s.m.terminate(after, Term::CondBr(commit, do_commit, latch));
            s.op(do_commit, "rayQuery_CommitNonOpaqueTriangleHit", Attr::NoUnwind, void, 182, &[rq]);
            s.m.terminate(do_commit, Term::Br(latch));
            s.m.terminate(latch, Term::Br(walk));

            let status = s.op(done, "rayQuery_StateScalar.i32", Attr::ReadOnly, i32t, 184, &[rq]);
            let iu = s.m.undef(i32t);
            let mask1 = s.m.i8(1);
            let align4 = s.m.i32(4);
            s.op(
                done,
                "rawBufferStore.i32",
                Attr::NoUnwind,
                void,
                140,
                &[out_uav, zero_i, iu, status, iu, iu, iu, mask1, align4],
            );
            s.m.terminate(done, Term::Ret);

            let mut dxil = s.finish();
            assert!(!dxil.is_empty());
            let names = dxil_names(&dxil);
            for expected in [
                "dx.op.rayQuery_StateScalar.i32",
                "dx.op.rayQuery_StateScalar.f32",
                "dx.op.rayQuery_StateVector.f32",
                "dx.op.rayQuery_CommitNonOpaqueTriangleHit",
                "dx.op.createHandleFromHeap",
                "dx.op.annotateHandle",
                "dx.op.rawBufferLoad.i32",
                "dx.op.getDimensions",
                "dx.op.sampleLevel.f32",
                "dx.op.unary.f32",
                "dx.op.binary.i32",
                "dx.op.binary.f32",
                "dx.op.tertiary.f32",
            ] {
                assert!(
                    names.iter().any(|n| n == expected),
                    "missing {expected} for packed_shifts={packed_shifts}; got {names:?}"
                );
            }
            if let Ok(mut validator) = Validator::load(Validator::default_path().as_deref()) {
                validator
                    .validate(&mut dxil)
                    .unwrap_or_else(|e| panic!("DXIL validation failed (packed_shifts={packed_shifts}): {e}"));
            }
        }
    }
}
