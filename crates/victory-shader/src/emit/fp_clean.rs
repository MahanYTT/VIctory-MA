//! Bidirectional f32 cleanliness, zero-sign, and `FLT_MIN` observability analysis.
//!
//! Under RDNA2's default `FLOAT_MODE` (`0xC0`), 32-bit floating-point ALU
//! instructions flush subnormal inputs and outputs to zero, whereas PC DXIL
//! lowering must otherwise emit software subnormal flushes (`v_log_f32`),
//! signed-zero ordering selects (`v_max_f32`/`v_min_f32`/`v_sin_f32` when
//! `!fast_fp()`), and 32-instruction subnormal paths (`v_cvt_f32_f64`) to keep
//! exact console semantics.
//!
//! This pass runs two CFG fixed-point analyses over [`Program`] before lowering:
//!
//! 1. **Forward non-denormal cleanliness (`step_fwd`)**: tracks which VGPRs
//!    (`all_v` on all lanes, `act_v` on currently active lanes with
//!    `all_v ⊆ act_v`) and SGPRs (`s`) provably hold no f32 denormal bit
//!    patterns (outputs of FTZ f32 VALU ops, non-subnormal constants,
//!    sign-bit-only `and 0x7fff_ffff` / `xor 0x8000_0000` / `or 0x8000_0000`,
//!    `max` with a positive normal constant, etc.). Whenever an instruction's
//!    source is clean, software FTZ guards like `v_log_f32`'s subnormal flush
//!    are elided without changing a single bit.
//! 2. **Backward observability (`step_bwd`)**: tracks per VGPR whether every
//!    reachable consumer is indifferent to replacing `±FLT_MIN` with `±0.0` of
//!    the same sign (`no_flt_min`, e.g. `v_cvt_f16_f32`, `v_cvt_i32_f32`,
//!    `v_cvt_u32_f32`, `v_trunc_f32`, `v_exp_f32`) and whether every reachable
//!    consumer is indifferent to replacing `-0.0` with `+0.0` (`no_zero_sign`,
//!    e.g. `abs`, unsigned/signed int conversions, clamped outputs, compares).
//!    When `dst_no_zero_sign` holds, strict `v_max_f32`/`v_min_f32` and
//!    `v_sin_f32` skip their signed-zero fixup selects; when `dst_no_flt_min`
//!    holds, `v_cvt_f32_f64` skips its 32-op subnormal/underflow path.
//!
//! Controlled by `VICTORY_FP_CLEAN` (default ON unless `0`, `off`, or `false`).
//! Fails closed (all flags false) on dynamic VGPR indexing, indirect jumps,
//! or instructions that alter f32 denormal mode (`s_denorm_mode` / `MODE`
//! bits 5:4).

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};

use crate::gfx10::{Fields, NULL, Operand, Valu};
use crate::ir::{EXEC, Exit, Inst, Program, Reg};
use crate::resource::inline;
use crate::structure::Structured;

/// `VICTORY_FP_CLEAN` (default on; `0`, `off`, or `false` disables).
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| super::lower::env_switch_on("VICTORY_FP_CLEAN"))
}

/// Compact 256-bit register set covering `v0..=v255` or `s0..=s255` (including
/// parked scalar codes from [`crate::ir::PARKED`] up).
#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct Regs([u64; 4]);

impl Regs {
    const NONE: Self = Self([0; 4]);
    const ALL: Self = Self([u64::MAX; 4]);

    #[inline]
    fn contains(self, reg: u8) -> bool {
        (self.0[usize::from(reg >> 6)] >> (reg & 63)) & 1 != 0
    }

    #[inline]
    fn insert(&mut self, reg: u8) {
        self.0[usize::from(reg >> 6)] |= 1u64 << (reg & 63);
    }

    #[inline]
    fn clear(&mut self, reg: u8) {
        self.0[usize::from(reg >> 6)] &= !(1u64 << (reg & 63));
    }

    #[inline]
    fn clear_range(&mut self, reg: u8, count: usize) {
        for k in 0..count {
            if let Some(r) = reg.checked_add(k as u8) {
                self.clear(r);
            }
        }
    }

    #[inline]
    fn intersect_with(&mut self, other: Self) -> bool {
        let mut changed = false;
        for (dst, src) in self.0.iter_mut().zip(other.0) {
            let next = *dst & src;
            if next != *dst {
                *dst = next;
                changed = true;
            }
        }
        changed
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct FwdState {
    /// Clean (not an f32 denormal) on ALL lanes (active and inactive).
    all_v: Regs,
    /// Clean (not an f32 denormal) on all currently active lanes (`all_v ⊆ act_v`).
    act_v: Regs,
    /// Clean SGPRs (including parked scalars).
    s: Regs,
}

impl FwdState {
    fn intersect_with(&mut self, other: Self) -> bool {
        let c1 = self.all_v.intersect_with(other.all_v);
        let c2 = self.act_v.intersect_with(other.act_v);
        let c3 = self.s.intersect_with(other.s);
        c1 || c2 || c3
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct BwdState {
    /// All reachable uses are indifferent to replacing `±FLT_MIN` with `±0.0` (same sign).
    no_flt_min: Regs,
    /// All reachable uses are indifferent to replacing `-0.0` with `+0.0`.
    no_zero_sign: Regs,
}

impl BwdState {
    const ALL: Self = Self {
        no_flt_min: Regs::ALL,
        no_zero_sign: Regs::ALL,
    };
    const NONE: Self = Self {
        no_flt_min: Regs::NONE,
        no_zero_sign: Regs::NONE,
    };

    fn intersect_with(&mut self, other: Self) -> bool {
        let c1 = self.no_flt_min.intersect_with(other.no_flt_min);
        let c2 = self.no_zero_sign.intersect_with(other.no_zero_sign);
        c1 || c2
    }
}

#[derive(Clone, Copy, Default, Debug)]
struct InstFpFlags {
    /// Bit `i` (`0..3`): `src[i]` is provably not an f32 denormal on active lanes.
    /// Bit `3`: implicit accumulator `dst` (`v_fmac_f32` / `v_mac_f32` / `v_dot2c_f32_f16`) is clean.
    clean_src: u8,
    /// All reachable uses of this instruction's VGPR `dst` are indifferent to `±FLT_MIN` vs `±0.0` (same sign).
    dst_no_flt_min: bool,
    /// All reachable uses of this instruction's VGPR `dst` are indifferent to `-0.0` vs `+0.0`.
    dst_no_zero_sign: bool,
}

/// Per-instruction `(block, inst)` cleanliness and observability facts, stored flat.
#[derive(Default, Debug, Clone)]
pub(crate) struct FpClean {
    block_offsets: Vec<usize>,
    flags: Vec<InstFpFlags>,
}

impl FpClean {
    #[inline]
    fn site(&self, b: usize, i: usize) -> Option<&InstFpFlags> {
        let base = *self.block_offsets.get(b)?;
        let end = *self.block_offsets.get(b + 1)?;
        let idx = base + i;
        (idx < end).then(|| &self.flags[idx])
    }

    #[inline]
    pub(crate) fn src_is_clean(&self, b: usize, i: usize, idx: usize) -> bool {
        if idx >= 4 {
            return false;
        }
        self.site(b, i).is_some_and(|f| (f.clean_src >> idx) & 1 != 0)
    }

    #[inline]
    pub(crate) fn dst_no_flt_min(&self, b: usize, i: usize) -> bool {
        self.site(b, i).is_some_and(|f| f.dst_no_flt_min)
    }

    #[inline]
    pub(crate) fn dst_no_zero_sign(&self, b: usize, i: usize) -> bool {
        self.site(b, i).is_some_and(|f| f.dst_no_zero_sign)
    }
}

/// True when `bits` as f32 is NOT a denormal (zero, normal, infinity, or NaN).
#[inline]
fn is_non_subnorm_f32_bits(bits: u32) -> bool {
    (bits & 0x7f80_0000) != 0 || (bits & 0x007f_ffff) == 0
}

#[inline]
fn is_pos_finite_normal_f32_bits(bits: u32) -> bool {
    (bits & 0x8000_0000) == 0 && f32::from_bits(bits).is_normal()
}

#[inline]
fn is_neg_finite_normal_f32_bits(bits: u32) -> bool {
    (bits & 0x8000_0000) != 0 && f32::from_bits(bits).is_normal()
}

#[inline]
fn const_operand_bits(op: &Operand) -> Option<u32> {
    match *op {
        Operand::Literal(x) => Some(x),
        Operand::Const(c) if c < 251 => inline(c),
        Operand::Scalar { code: NULL, .. } => Some(0),
        _ => None,
    }
}

#[inline]
fn const_operand_f32_bits(v: &Valu, idx: usize) -> Option<u32> {
    let mut bits = const_operand_bits(v.src.get(idx)?)?;
    if (v.abs >> idx) & 1 != 0 {
        bits &= 0x7fff_ffff;
    }
    if (v.neg >> idx) & 1 != 0 {
        bits ^= 0x8000_0000;
    }
    Some(bits)
}

#[inline]
fn is_op_clean(op: &Operand, state: &FwdState, wave64: bool) -> bool {
    match *op {
        Operand::Vector { reg, .. } => state.act_v.contains(reg),
        Operand::Scalar { code, .. } => {
            code == NULL || (code == 127 && !wave64) || state.s.contains(code)
        }
        Operand::Literal(x) => is_non_subnorm_f32_bits(x),
        Operand::Const(c) => c < 251 && inline(c).is_some_and(is_non_subnorm_f32_bits),
        Operand::Attr { .. } => false,
    }
}

/// f32 VALU instructions whose exact IEEE-754 outputs mathematically cannot be
/// f32 subnormals even on non-FTZ host GPUs / WARP.
///
/// Deliberately excludes arithmetic ops that can underflow to subnormals when
/// DXIL runs without hardware FTZ (`v_add_f32`, `v_sub_f32`, `v_mul_f32`,
/// `v_fma_f32`, `v_mad_f32`, `v_rcp_f32`, `v_exp_f32`, `v_fract_f32`,
/// `v_div_fmas_f32`, `v_cubema_f32`), bit-level subnormal constructors
/// (`v_cvt_f32_f64`, `v_div_scale_f32`, `v_div_fixup_f32`, `v_ldexp_f32`), and
/// min/max/med3 (which are checked against operands/constants separately).
fn is_always_clean_f32_valu(name: &str) -> bool {
    matches!(
        name,
        "v_rsq_f32"
            | "v_sqrt_f32"
            | "v_log_f32"
            | "v_floor_f32"
            | "v_ceil_f32"
            | "v_trunc_f32"
            | "v_rndne_f32"
            | "v_frexp_mant_f32"
            | "v_cubeid_f32"
            | "v_cvt_f32_i32"
            | "v_cvt_f32_u32"
            | "v_cvt_f32_f16"
            | "v_cvt_f32_ubyte0"
            | "v_cvt_f32_ubyte1"
            | "v_cvt_f32_ubyte2"
            | "v_cvt_f32_ubyte3"
            | "v_cvt_off_f32_i4"
    )
}

fn is_pos_finite_ge_two_flt_min_bits(bits: u32) -> bool {
    (bits & 0x8000_0000) == 0 && {
        let exp = (bits >> 23) & 0xff;
        exp >= 2 && exp < 0xff
    }
}

fn is_neg_finite_le_neg_two_flt_min_bits(bits: u32) -> bool {
    (bits & 0x8000_0000) != 0 && {
        let exp = (bits >> 23) & 0xff;
        exp >= 2 && exp < 0xff
    }
}

fn exec_unmasks(inst: &Inst) -> bool {
    let writes_exec = inst
        .writes
        .iter()
        .any(|&(r, _)| matches!(r, Reg::S(c) if c == EXEC || c == EXEC + 1));
    if !writes_exec {
        return false;
    }
    let name = inst.name();
    !(name.starts_with("v_cmpx_")
        || name.starts_with("s_and_saveexec_")
        || name.starts_with("s_andn1_saveexec_"))
}

fn modifies_f32_denorm_mode(inst: &Inst) -> bool {
    match (inst.name(), &inst.fields) {
        ("s_denorm_mode", _) => true,
        ("s_setreg_imm32_b32" | "s_setreg_b32", Fields::Sop { imm: Some(h), .. }) => {
            let (id, off, size) = (h & 0x3F, (h >> 6) & 0x1F, ((h >> 11) & 0x1F) + 1);
            id == 1 && off < 6 && off + size > 4
        }
        _ => false,
    }
}

fn uses_dynamic_vgprs(p: &Program) -> bool {
    p.blocks.iter().flat_map(|b| &b.insts).any(|i| {
        let n = i.name();
        n.starts_with("v_movrel")
            || n.starts_with("v_swaprel")
            || n.starts_with("s_set_gpr_idx")
    })
}

fn step_fwd(state: &mut FwdState, inst: &Inst, exec_all: bool, wave64: bool) -> u8 {
    if super::sites::Synthetic::of(&inst.machine).is_some() {
        for &(r, _) in &inst.writes {
            match r {
                Reg::V(reg) => {
                    state.act_v.clear(reg);
                    state.all_v.clear(reg);
                }
                Reg::S(code) => state.s.clear(code),
                Reg::Scc => {}
            }
        }
        return 0;
    }

    let name = inst.name();
    let fields = &inst.fields;

    // 1. Record source cleanliness before updating destinations.
    let mut clean_src = 0u8;
    if let Fields::Valu(v) = fields {
        let no_dpp = v.dpp.is_none();
        for (idx, op) in v.src.iter().enumerate().take(3) {
            let sdwa_ok = v.sdwa.is_none_or(|s| idx >= 2 || s.src_sel[idx] == 6);
            if no_dpp && sdwa_ok && is_op_clean(op, state, wave64) {
                clean_src |= 1 << idx;
            }
        }
        if no_dpp
            && v.sdwa.is_none()
            && let Some(Operand::Vector { reg, .. }) = v.dst
            && state.act_v.contains(reg)
        {
            clean_src |= 1 << 3;
        }
    }

    // 2. EXEC + SGPR updates.
    if exec_unmasks(inst) {
        // Inactive lanes may become active: only all-lane guarantees survive.
        state.act_v = state.all_v;
    }

    let mut handled_sgpr_dst: Option<u8> = None;
    match fields {
        Fields::Sop {
            dst: Some(Operand::Scalar { code, dwords: 1 }),
            src,
            ..
        } if *code != NULL && *code != EXEC && *code != EXEC + 1 => {
            let clean = match name {
                "s_mov_b32" if !src.is_empty() => Some(is_op_clean(&src[0], state, wave64)),
                "s_cmov_b32" if !src.is_empty() => {
                    Some(state.s.contains(*code) && is_op_clean(&src[0], state, wave64))
                }
                "s_cselect_b32" if src.len() >= 2 => {
                    Some(is_op_clean(&src[0], state, wave64) && is_op_clean(&src[1], state, wave64))
                }
                "s_and_b32" if src.len() >= 2 => {
                    if const_operand_bits(&src[0]) == Some(0x7fff_ffff) {
                        Some(is_op_clean(&src[1], state, wave64))
                    } else if const_operand_bits(&src[1]) == Some(0x7fff_ffff) {
                        Some(is_op_clean(&src[0], state, wave64))
                    } else {
                        None
                    }
                }
                "s_xor_b32" | "s_or_b32" if src.len() >= 2 => {
                    if const_operand_bits(&src[0]) == Some(0x8000_0000) {
                        Some(is_op_clean(&src[1], state, wave64))
                    } else if const_operand_bits(&src[1]) == Some(0x8000_0000) {
                        Some(is_op_clean(&src[0], state, wave64))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(c) = clean {
                if c {
                    state.s.insert(*code);
                } else {
                    state.s.clear(*code);
                }
                handled_sgpr_dst = Some(*code);
            }
        }
        Fields::Valu(v) if name == "v_readfirstlane_b32" => {
            if let Some(Operand::Scalar { code, .. }) = v.dst
                && code != NULL
                && code != EXEC
                && code != EXEC + 1
                && !v.src.is_empty()
            {
                // When EXEC == 0, `v_readfirstlane_b32` reads lane 0, so a vector source must
                // be clean across all lanes (`all_v`), not merely active lanes (`act_v`).
                let src_clean = match v.src[0] {
                    Operand::Vector { reg, .. } => state.all_v.contains(reg),
                    ref op => is_op_clean(op, state, wave64),
                };
                if src_clean {
                    state.s.insert(code);
                } else {
                    state.s.clear(code);
                }
                handled_sgpr_dst = Some(code);
            }
        }
        _ => {}
    }
    for &(r, _) in &inst.writes {
        if let Reg::S(c) = r
            && handled_sgpr_dst != Some(c)
        {
            state.s.clear(c);
        }
    }

    // 3. VGPR updates.
    if name.starts_with("v_movrel")
        || name.starts_with("v_swaprel")
        || name.starts_with("s_set_gpr_idx")
    {
        state.all_v = Regs::NONE;
        state.act_v = Regs::NONE;
        return clean_src;
    }

    match fields {
        Fields::Valu(v) => {
            if name == "v_swap_b32" {
                if let (
                    Some(Operand::Vector { reg: d, .. }),
                    Some(Operand::Vector { reg: s, .. }),
                ) = (v.dst, v.src.first().copied())
                {
                    let ad = state.act_v.contains(d);
                    let as_ = state.act_v.contains(s);
                    let ld = state.all_v.contains(d);
                    let ls = state.all_v.contains(s);
                    if as_ {
                        state.act_v.insert(d);
                    } else {
                        state.act_v.clear(d);
                    }
                    if ad {
                        state.act_v.insert(s);
                    } else {
                        state.act_v.clear(s);
                    }
                    if exec_all {
                        if ls {
                            state.all_v.insert(d);
                        } else {
                            state.all_v.clear(d);
                        }
                        if ld {
                            state.all_v.insert(s);
                        } else {
                            state.all_v.clear(s);
                        }
                    } else if ld && ls {
                        state.all_v.insert(d);
                        state.all_v.insert(s);
                    } else {
                        state.all_v.clear(d);
                        state.all_v.clear(s);
                    }
                }
                return clean_src;
            }
            if let Some(Operand::Vector { reg, dwords }) = v.dst {
                let single_full = dwords == 1
                    && v.dpp.is_none()
                    && v.sdwa.is_none_or(|s| s.dst_sel == 6)
                    && name != "v_writelane_b32"
                    && !name.starts_with("v_permlane");
                let no_div2 = v.omod != 3;
                let pos_bound = |bits: u32| {
                    if no_div2 {
                        is_pos_finite_normal_f32_bits(bits)
                    } else {
                        is_pos_finite_ge_two_flt_min_bits(bits)
                    }
                };
                let neg_bound = |bits: u32| {
                    if no_div2 {
                        is_neg_finite_normal_f32_bits(bits)
                    } else {
                        is_neg_finite_le_neg_two_flt_min_bits(bits)
                    }
                };
                let produces_clean = if single_full {
                    if is_always_clean_f32_valu(name) && no_div2 {
                        true
                    } else if v.sdwa.is_none() {
                        match name {
                            "v_mov_b32" if !v.src.is_empty() => {
                                no_div2 && is_op_clean(&v.src[0], state, wave64)
                            }
                            "v_cndmask_b32" if v.src.len() >= 2 => {
                                no_div2
                                    && is_op_clean(&v.src[0], state, wave64)
                                    && is_op_clean(&v.src[1], state, wave64)
                            }
                            "v_and_b32" if v.src.len() >= 2 => {
                                no_div2
                                    && ((const_operand_bits(&v.src[0]) == Some(0x7fff_ffff)
                                        && is_op_clean(&v.src[1], state, wave64))
                                        || (const_operand_bits(&v.src[1]) == Some(0x7fff_ffff)
                                            && is_op_clean(&v.src[0], state, wave64)))
                            }
                            "v_xor_b32" | "v_or_b32" if v.src.len() >= 2 => {
                                no_div2
                                    && ((const_operand_bits(&v.src[0]) == Some(0x8000_0000)
                                        && is_op_clean(&v.src[1], state, wave64))
                                        || (const_operand_bits(&v.src[1]) == Some(0x8000_0000)
                                            && is_op_clean(&v.src[0], state, wave64)))
                            }
                            "v_max_f32" if v.src.len() >= 2 => {
                                (no_div2
                                    && is_op_clean(&v.src[0], state, wave64)
                                    && is_op_clean(&v.src[1], state, wave64))
                                    || const_operand_f32_bits(v, 0).is_some_and(pos_bound)
                                    || const_operand_f32_bits(v, 1).is_some_and(pos_bound)
                            }
                            "v_min_f32" if v.src.len() >= 2 => {
                                (no_div2
                                    && is_op_clean(&v.src[0], state, wave64)
                                    && is_op_clean(&v.src[1], state, wave64))
                                    || const_operand_f32_bits(v, 0).is_some_and(neg_bound)
                                    || const_operand_f32_bits(v, 1).is_some_and(neg_bound)
                            }
                            "v_max3_f32" if v.src.len() >= 3 => {
                                (no_div2 && (0..3).all(|k| is_op_clean(&v.src[k], state, wave64)))
                                    || (0..3).any(|k| {
                                        const_operand_f32_bits(v, k).is_some_and(pos_bound)
                                    })
                            }
                            "v_min3_f32" if v.src.len() >= 3 => {
                                (no_div2 && (0..3).all(|k| is_op_clean(&v.src[k], state, wave64)))
                                    || (0..3).any(|k| {
                                        const_operand_f32_bits(v, k).is_some_and(neg_bound)
                                    })
                            }
                            "v_med3_f32" if v.src.len() >= 3 => {
                                no_div2 && (0..3).all(|k| is_op_clean(&v.src[k], state, wave64))
                            }
                            "v_div_fixup_f32" if !v.src.is_empty() => {
                                no_div2 && is_op_clean(&v.src[0], state, wave64)
                            }
                            _ => false,
                        }
                    } else {
                        false
                    }
                } else {
                    false
                };
                if produces_clean {
                    state.act_v.insert(reg);
                    if exec_all {
                        state.all_v.insert(reg);
                    }
                } else {
                    let n = usize::from(dwords.max(1));
                    state.act_v.clear_range(reg, n);
                    state.all_v.clear_range(reg, n);
                }
            }
        }
        _ => {
            for &(r, _) in &inst.writes {
                if let Reg::V(reg) = r {
                    state.act_v.clear(reg);
                    state.all_v.clear(reg);
                }
            }
        }
    }

    clean_src
}

#[inline]
fn is_finite_ge_pow2_neg100(bits: u32) -> bool {
    let exp = (bits >> 23) & 0xff;
    (27..255).contains(&exp)
}

#[inline]
fn is_finite_ge_pow2_neg99(bits: u32) -> bool {
    let exp = (bits >> 23) & 0xff;
    (28..255).contains(&exp)
}

#[inline]
fn is_finite_lt_one(bits: u32) -> bool {
    let exp = (bits >> 23) & 0xff;
    exp < 127
}

#[inline]
fn is_finite_le_one(bits: u32) -> bool {
    (bits & 0x7fff_ffff) <= 0x3f80_0000
}

#[inline]
fn is_finite_normal(bits: u32) -> bool {
    f32::from_bits(bits).is_normal()
}

#[inline]
fn is_finite_gt_flt_min_mag(bits: u32) -> bool {
    let mag = bits & 0x7fff_ffff;
    mag > 0x0080_0000 && (bits & 0x7f80_0000) != 0x7f80_0000
}

/// Backward transfer over one instruction: returns `(dst_no_flt_min, dst_no_zero_sign)`
/// for this instruction's destination VGPR, and updates `state` from post-inst to pre-inst.
fn step_bwd(p: &Program, state: &mut BwdState, inst: &Inst, exec_all: bool) -> (bool, bool) {
    if super::sites::Synthetic::of(&inst.machine).is_some() {
        for &(r, _) in &inst.reads {
            if let Reg::V(reg) = r {
                state.no_flt_min.clear(reg);
                state.no_zero_sign.clear(reg);
            }
        }
        return (false, false);
    }

    let name = inst.name();
    if name.starts_with("v_movrel")
        || name.starts_with("v_swaprel")
        || name.starts_with("s_set_gpr_idx")
    {
        *state = BwdState::NONE;
        return (false, false);
    }

    let post = *state;
    let mut dst_nfm = false;
    let mut dst_nzs = false;

    match &inst.fields {
        Fields::Valu(v) => {
            if let Some(Operand::Vector { reg, dwords: 1 }) = v.dst
                && v.dpp.is_none()
                && v.sdwa.is_none_or(|s| s.dst_sel == 6)
                && name != "v_swap_b32"
                && name != "v_writelane_b32"
            {
                dst_nfm = post.no_flt_min.contains(reg);
                dst_nzs = post.no_zero_sign.contains(reg);
            }
            if name == "v_swap_b32" {
                if let (
                    Some(Operand::Vector { reg: d, .. }),
                    Some(Operand::Vector { reg: s, .. }),
                ) = (v.dst, v.src.first().copied())
                {
                    let (nfm_d, nfm_s) = (post.no_flt_min.contains(d), post.no_flt_min.contains(s));
                    let (nzs_d, nzs_s) =
                        (post.no_zero_sign.contains(d), post.no_zero_sign.contains(s));
                    if exec_all {
                        if nfm_s {
                            state.no_flt_min.insert(d);
                        } else {
                            state.no_flt_min.clear(d);
                        }
                        if nfm_d {
                            state.no_flt_min.insert(s);
                        } else {
                            state.no_flt_min.clear(s);
                        }
                        if nzs_s {
                            state.no_zero_sign.insert(d);
                        } else {
                            state.no_zero_sign.clear(d);
                        }
                        if nzs_d {
                            state.no_zero_sign.insert(s);
                        } else {
                            state.no_zero_sign.clear(s);
                        }
                    } else {
                        if !(nfm_d && nfm_s) {
                            state.no_flt_min.clear(d);
                            state.no_flt_min.clear(s);
                        }
                        if !(nzs_d && nzs_s) {
                            state.no_zero_sign.clear(d);
                            state.no_zero_sign.clear(s);
                        }
                    }
                }
                return (false, false);
            }

            let partial_16 = name.ends_with("_f16")
                || name.ends_with("_u16")
                || name.ends_with("_i16")
                || name.ends_with("_b16")
                || name.contains("_f16_")
                || name.contains("_u16_")
                || name.contains("_i16_")
                || name.contains("_b16_");
            let is_packed_full32 = name.starts_with("v_pk_")
                || name.starts_with("v_cvt_pk")
                || name.starts_with("v_cvt_f32_")
                || name.starts_with("v_cvt_u32_")
                || name.starts_with("v_cvt_i32_")
                || name.starts_with("v_pack_b32_")
                || name.starts_with("v_dot");
            let reads_dst = v.dpp.is_some()
                || v.sdwa.is_some()
                || name == "v_writelane_b32"
                || name.starts_with("v_fmac_")
                || name.starts_with("v_mac_")
                || name.contains("dot4c")
                || name.contains("dot2c")
                || name.contains("dot8c")
                || (partial_16 && !is_packed_full32);
            if exec_all
                && !reads_dst
                && let Some(Operand::Vector { reg, dwords }) = v.dst
            {
                for k in 0..dwords.max(1) {
                    if let Some(r) = reg.checked_add(k) {
                        state.no_flt_min.insert(r);
                        state.no_zero_sign.insert(r);
                    }
                }
            }

            let plain_mods = v.dpp.is_none() && v.sdwa.is_none();
            let eff_d_nzs = dst_nzs || v.clamp;
            // `omod = 3` (halving) canonicalizes `-0.0` to `+0.0`, whereas `-FLT_MIN * 0.5`
            // flushes to `-0.0`, so halving preserves `no_flt_min` only when zero sign is unobserved.
            let omod_preserves_small = v.omod == 0 || (v.omod == 3 && eff_d_nzs);

            let src_flags = |idx: usize| -> (bool, bool) {
                if !plain_mods {
                    return (false, false);
                }
                let abs_src = (v.abs >> idx) & 1 != 0;
                let (nfm, mut nzs) = match name {
                    "v_cvt_f16_f32" | "v_cvt_pkrtz_f16_f32" => (true, false),
                    "v_cvt_i32_f32"
                    | "v_cvt_u32_f32"
                    | "v_cvt_rpi_i32_f32"
                    | "v_cvt_pknorm_i16_f32"
                    | "v_cvt_pknorm_u16_f32" => (true, true),
                    "v_cvt_pk_u8_f32" if idx == 0 => (true, true),
                    "v_cvt_flr_i32_f32" => (false, true),
                    "v_trunc_f32" | "v_rndne_f32" => (true, eff_d_nzs),
                    "v_floor_f32" | "v_ceil_f32" | "v_fract_f32" => (false, eff_d_nzs),
                    "v_exp_f32" | "v_cos_f32" => (true, true),
                    "v_log_f32" => (false, true),
                    "v_sin_f32" | "v_sqrt_f32" => (false, eff_d_nzs),
                    _ if (name.starts_with("v_cmp_") || name.starts_with("v_cmpx_"))
                        && name.ends_with("_f32")
                        && !name.contains("_class_")
                        && idx < 2 =>
                    {
                        let other = 1 - idx;
                        let nfm = const_operand_f32_bits(v, other)
                            .is_some_and(is_finite_gt_flt_min_mag);
                        (nfm, true)
                    }
                    "v_add_f32" | "v_sub_f32" | "v_subrev_f32" if idx < 2 => {
                        let other = 1 - idx;
                        let ob = const_operand_f32_bits(v, other);
                        let nfm = ob.is_some_and(is_finite_ge_pow2_neg100);
                        let nzs = eff_d_nzs || ob.is_some_and(is_finite_normal);
                        (nfm, nzs)
                    }
                    "v_mul_f32" if idx < 2 => {
                        let other = 1 - idx;
                        let ob = const_operand_f32_bits(v, other);
                        let nfm = omod_preserves_small
                            && (ob.is_some_and(is_finite_lt_one)
                                || (dst_nfm && ob.is_some_and(is_finite_le_one)));
                        (nfm, eff_d_nzs)
                    }
                    "v_mul_legacy_f32" if idx < 2 => {
                        let other = 1 - idx;
                        let ob = const_operand_f32_bits(v, other);
                        let is_zero = ob.is_some_and(|k| (k & 0x7fff_ffff) == 0);
                        let nfm = is_zero
                            || (eff_d_nzs
                                && omod_preserves_small
                                && (ob.is_some_and(is_finite_lt_one)
                                    || (dst_nfm && ob.is_some_and(is_finite_le_one))));
                        (nfm, eff_d_nzs || is_zero)
                    }
                    "v_fma_f32"
                    | "v_mad_f32"
                    | "v_fmaak_f32"
                    | "v_madak_f32"
                    | "v_fmamk_f32"
                    | "v_madmk_f32"
                    | "v_fma_legacy_f32"
                    | "v_mad_legacy_f32" => {
                        let nfm = if idx < 2 {
                            let other = 1 - idx;
                            let ob = const_operand_f32_bits(v, other);
                            let cb = const_operand_f32_bits(v, 2);
                            ob.is_some_and(|k| (k & 0x7fff_ffff) == 0)
                                || (ob.is_some_and(is_finite_le_one)
                                    && cb.is_some_and(is_finite_ge_pow2_neg99))
                        } else {
                            false
                        };
                        let nzs = eff_d_nzs
                            || (idx < 2
                                && const_operand_f32_bits(v, 2).is_some_and(is_finite_normal));
                        (nfm, nzs)
                    }
                    "v_fmac_f32" | "v_mac_f32" | "v_fmac_legacy_f32" | "v_mac_legacy_f32" => {
                        let nfm = if idx < 2 {
                            let other = 1 - idx;
                            const_operand_f32_bits(v, other)
                                .is_some_and(|k| (k & 0x7fff_ffff) == 0)
                        } else {
                            false
                        };
                        (nfm, eff_d_nzs)
                    }
                    "v_fma_mix_f32" if idx < 3 && ((v.opsel_hi >> idx) & 1 == 0) => {
                        let mix_abs = (v.neg_hi >> idx) & 1 != 0;
                        (false, eff_d_nzs || mix_abs)
                    }
                    "v_min_f32" | "v_max_f32" if idx < 2 => {
                        let other = 1 - idx;
                        let ob = const_operand_f32_bits(v, other);
                        let dominated = ob.is_some_and(|k| {
                            is_finite_gt_flt_min_mag(k)
                                && if name == "v_max_f32" {
                                    (k & 0x8000_0000) == 0
                                } else {
                                    (k & 0x8000_0000) != 0
                                }
                        });
                        let prop = dst_nfm && eff_d_nzs && omod_preserves_small;
                        (dominated || prop, eff_d_nzs)
                    }
                    "v_min3_f32" | "v_max3_f32" | "v_med3_f32" => {
                        let prop = dst_nfm && eff_d_nzs && omod_preserves_small;
                        (prop, eff_d_nzs)
                    }
                    "v_mov_b32" if idx == 0 => {
                        (dst_nfm && omod_preserves_small, eff_d_nzs || abs_src)
                    }
                    "v_cndmask_b32" if idx < 2 => {
                        (dst_nfm && omod_preserves_small, eff_d_nzs || abs_src)
                    }
                    "v_and_b32" if idx < 2 && v.src.len() >= 2 => {
                        let other = 1 - idx;
                        if const_operand_bits(&v.src[other]) == Some(0x7fff_ffff) {
                            (dst_nfm, true)
                        } else {
                            (false, false)
                        }
                    }
                    "v_xor_b32" | "v_or_b32" if idx < 2 && v.src.len() >= 2 => {
                        let other = 1 - idx;
                        if const_operand_bits(&v.src[other]) == Some(0x8000_0000) {
                            (dst_nfm, dst_nzs)
                        } else {
                            (false, false)
                        }
                    }
                    _ => (false, false),
                };
                if abs_src && name.ends_with("_f32") {
                    nzs = true;
                }
                (nfm, nzs)
            };

            for (idx, op) in v.src.iter().enumerate() {
                if let Operand::Vector { reg, dwords } = *op {
                    let (nfm, nzs) = if dwords == 1 {
                        src_flags(idx)
                    } else {
                        (false, false)
                    };
                    for k in 0..dwords.max(1) {
                        if let Some(r) = reg.checked_add(k) {
                            if !nfm {
                                state.no_flt_min.clear(r);
                            }
                            if !nzs {
                                state.no_zero_sign.clear(r);
                            }
                        }
                    }
                }
            }
            if reads_dst
                && let Some(Operand::Vector { reg, dwords }) = v.dst
            {
                let (nfm, nzs) = if dwords == 1
                    && plain_mods
                    && matches!(
                        name,
                        "v_fmac_f32" | "v_mac_f32" | "v_fmac_legacy_f32" | "v_mac_legacy_f32"
                    )
                {
                    (false, eff_d_nzs)
                } else {
                    (false, false)
                };
                for k in 0..dwords.max(1) {
                    if let Some(r) = reg.checked_add(k) {
                        if !nfm {
                            state.no_flt_min.clear(r);
                        }
                        if !nzs {
                            state.no_zero_sign.clear(r);
                        }
                    }
                }
            }
        }
        _ if matches!(&inst.fields, Fields::Sop { .. } | Fields::Smem { .. }) => {
            // Scalar ALU / scalar memory only touch SGPRs/SCC/EXEC/M0; no VGPR
            // cleanliness or observability state changes.
        }
        _ => {
            let op_reads = crate::ir::operand_reads(p, inst);
            let preserves_dst = (matches!(&inst.fields, Fields::Ds { .. })
                && (name.ends_with("_d16") || name.ends_with("_d16_hi")))
                || (matches!(&inst.fields, Fields::Vintrp { .. })
                    && name.starts_with("v_interp_p2"));
            if exec_all && !preserves_dst {
                for &(r, _) in &inst.writes {
                    if let Reg::V(reg) = r
                        && !op_reads.contains(&Reg::V(reg))
                    {
                        state.no_flt_min.insert(reg);
                        state.no_zero_sign.insert(reg);
                    }
                }
            }
            if preserves_dst {
                for &(r, _) in &inst.writes {
                    if let Reg::V(reg) = r {
                        state.no_flt_min.clear(reg);
                        state.no_zero_sign.clear(reg);
                    }
                }
            }
            for r in op_reads {
                if let Reg::V(reg) = r {
                    state.no_flt_min.clear(reg);
                    state.no_zero_sign.clear(reg);
                }
            }
        }
    }

    (dst_nfm, dst_nzs)
}

/// Runs bidirectional f32 cleanliness and zero-sign / `FLT_MIN` observability
/// analysis over `p` and `st`.
pub(crate) fn analyze(p: &Program, st: &Structured, whole: Option<&[bool]>) -> FpClean {
    let n = p.blocks.len();
    if n == 0 || uses_dynamic_vgprs(p) {
        return FpClean::default();
    }
    let wave64 = p.wave64;
    let has_indirect = p.blocks.iter().any(|b| b.exit == Exit::Indirect);
    let denorm_mode_changed = p
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .any(modifies_f32_denorm_mode);

    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for b in 0..n {
        for t in p.blocks[b].exit.successors() {
            if t < n {
                preds[t].push(b);
            }
        }
    }

    let order = crate::ir::reverse_postorder(&p.blocks);
    let mut rpo = vec![usize::MAX; n];
    for (rank, &b) in order.iter().enumerate() {
        rpo[b] = rank;
    }

    let exec_all_at = |b: usize, i: usize| -> bool {
        st.left.is_empty()
            && whole.is_some_and(|w| w.get(b).copied().unwrap_or(false))
            && st
                .guards
                .get(b)
                .and_then(|g| g.get(i))
                .copied()
                .flatten()
                .is_none()
    };

    let mut block_offsets = Vec::with_capacity(n + 1);
    let mut total_insts = 0usize;
    for blk in &p.blocks {
        block_offsets.push(total_insts);
        total_insts += blk.insts.len();
    }
    block_offsets.push(total_insts);
    let mut flags = vec![InstFpFlags::default(); total_insts];

    // --- Pass 1: Forward non-denormal cleanliness CFG fixed-point ---
    if !denorm_mode_changed {
        let mut force_empty_entry = vec![false; n];
        force_empty_entry[0] = true;
        if has_indirect {
            force_empty_entry.fill(true);
        }

        let mut fwd_in: Vec<Option<FwdState>> = vec![None; n];
        let mut fwd_out: Vec<Option<FwdState>> = vec![None; n];
        let mut q: BinaryHeap<Reverse<(usize, usize)>> = BinaryHeap::with_capacity(n);
        let mut in_q = vec![false; n];
        for b in 0..n {
            if force_empty_entry[b] || preds[b].is_empty() {
                fwd_in[b] = Some(FwdState::default());
                q.push(Reverse((rpo[b], b)));
                in_q[b] = true;
            }
        }
        while let Some(Reverse((_, b))) = q.pop() {
            in_q[b] = false;
            let mut st_cur = fwd_in[b].unwrap_or_default();
            for (i, inst) in p.blocks[b].insts.iter().enumerate() {
                let _ = step_fwd(&mut st_cur, inst, exec_all_at(b, i), wave64);
            }
            if fwd_out[b] == Some(st_cur) {
                continue;
            }
            fwd_out[b] = Some(st_cur);
            for t in p.blocks[b].exit.successors() {
                if t >= n || force_empty_entry[t] {
                    continue;
                }
                let changed = match &mut fwd_in[t] {
                    None => {
                        fwd_in[t] = Some(st_cur);
                        true
                    }
                    Some(cur) => cur.intersect_with(st_cur),
                };
                if changed && !in_q[t] {
                    q.push(Reverse((rpo[t], t)));
                    in_q[t] = true;
                }
            }
        }

        for b in 0..n {
            let mut st_cur = fwd_in[b].unwrap_or_default();
            let base = block_offsets[b];
            for (i, inst) in p.blocks[b].insts.iter().enumerate() {
                let clean_src = step_fwd(&mut st_cur, inst, exec_all_at(b, i), wave64);
                flags[base + i].clean_src = clean_src;
            }
        }
    }

    // --- Pass 2: Backward no_flt_min / no_zero_sign CFG fixed-point ---
    if !has_indirect {
        let mut bwd_out: Vec<Option<BwdState>> = vec![None; n];
        let mut bwd_in: Vec<Option<BwdState>> = vec![None; n];
        let mut can_reach_end = vec![false; n];
        let mut reach_q: VecDeque<usize> = VecDeque::with_capacity(n);
        for b in 0..n {
            if p.blocks[b].exit == Exit::End {
                can_reach_end[b] = true;
                reach_q.push_back(b);
            }
        }
        while let Some(b) = reach_q.pop_front() {
            for &pred in &preds[b] {
                if !can_reach_end[pred] {
                    can_reach_end[pred] = true;
                    reach_q.push_back(pred);
                }
            }
        }
        let post_key = |b: usize| if rpo[b] == usize::MAX { 0 } else { order.len() - rpo[b] };
        let mut bq: BinaryHeap<Reverse<(usize, usize)>> = BinaryHeap::with_capacity(n);
        let mut in_bq = vec![false; n];
        for b in (0..n).rev() {
            if p.blocks[b].exit.successors().is_empty() {
                let init = if p.blocks[b].exit == Exit::End {
                    BwdState::ALL
                } else {
                    BwdState::NONE
                };
                bwd_out[b] = Some(init);
                bq.push(Reverse((post_key(b), b)));
                in_bq[b] = true;
            } else if !can_reach_end[b] {
                // Exitless loop / closed component: seed conservative NONE.
                bwd_out[b] = Some(BwdState::NONE);
                bq.push(Reverse((post_key(b), b)));
                in_bq[b] = true;
            }
        }
        while let Some(Reverse((_, b))) = bq.pop() {
            in_bq[b] = false;
            let mut st_cur = bwd_out[b].unwrap_or(BwdState::NONE);
            for (i, inst) in p.blocks[b].insts.iter().enumerate().rev() {
                let _ = step_bwd(p, &mut st_cur, inst, exec_all_at(b, i));
            }
            if bwd_in[b] == Some(st_cur) {
                continue;
            }
            bwd_in[b] = Some(st_cur);
            for &pred in &preds[b] {
                let changed = match &mut bwd_out[pred] {
                    None => {
                        bwd_out[pred] = Some(st_cur);
                        true
                    }
                    Some(cur) => cur.intersect_with(st_cur),
                };
                if changed && !in_bq[pred] {
                    bq.push(Reverse((post_key(pred), pred)));
                    in_bq[pred] = true;
                }
            }
        }

        for b in 0..n {
            let succs = p.blocks[b].exit.successors();
            let mut st_cur = if succs.is_empty() {
                if p.blocks[b].exit == Exit::End {
                    BwdState::ALL
                } else {
                    BwdState::NONE
                }
            } else {
                let mut acc = BwdState::ALL;
                for s in succs {
                    if let Some(sin) = bwd_in.get(s).and_then(|x| *x) {
                        acc.intersect_with(sin);
                    } else {
                        acc = BwdState::NONE;
                        break;
                    }
                }
                acc
            };
            let base = block_offsets[b];
            for (i, inst) in p.blocks[b].insts.iter().enumerate().rev() {
                let (nfm, nzs) = step_bwd(p, &mut st_cur, inst, exec_all_at(b, i));
                flags[base + i].dst_no_flt_min = nfm;
                flags[base + i].dst_no_zero_sign = nzs;
            }
        }
    }

    FpClean { block_offsets, flags }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_and_analyze(words: &[u32]) -> (Program, FpClean) {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let p = crate::ir::build(&bytes, false, 16).unwrap();
        let st = crate::structure::structure(&p).unwrap();
        let whole = crate::emit::lower::all_lane_blocks(&st);
        let fp = analyze(&p, &st, whole.as_deref());
        (p, fp)
    }

    #[test]
    fn clean_valu_output_and_sign_mask_prove_v_log_f32_clean() {
        // v_cvt_f32_u32 v1, v0         ; VOP1 op 0x06 (exact IEEE output never subnormal)
        // v_and_b32 v2, 0x7fffffff, v1 ; VOP2 op 0x1b, vdst=2, vsrc1=1, src0=255 + lit
        // v_log_f32 v3, v2             ; VOP1 op 0x27, vdst=3, src0=256+2
        // v_mul_f32 v4, 0.5, v0        ; VOP2 op 0x08 (may underflow on non-FTZ host -> dirty)
        // v_log_f32 v5, v4             ; must stay dirty
        // s_endpgm
        let words = [
            (0x3f << 25) | (1 << 17) | (0x06 << 9) | (256 + 0),
            (0x1b << 25) | (2 << 17) | (1 << 9) | 0xff,
            0x7fff_ffff,
            (0x3f << 25) | (3 << 17) | (0x27 << 9) | (256 + 2),
            (0x08 << 25) | (4 << 17) | (0 << 9) | 240,
            (0x3f << 25) | (5 << 17) | (0x27 << 9) | (256 + 4),
            0xbf81_0000,
        ];
        let (_, fp) = build_and_analyze(&words);
        assert!(
            !fp.src_is_clean(0, 0, 0),
            "entry VGPR v0 is unknown and must start dirty"
        );
        assert!(
            fp.src_is_clean(0, 1, 1),
            "v_cvt_f32_u32 output v1 is mathematically non-denormal on all hosts"
        );
        assert!(
            fp.src_is_clean(0, 2, 0),
            "sign-bit mask 0x7fffffff preserves non-denormal cleanliness into v_log_f32"
        );
        assert!(
            !fp.src_is_clean(0, 4, 0),
            "v_mul_f32 can underflow to a subnormal on non-FTZ hosts and must stay dirty"
        );
    }

    #[test]
    fn denormal_literal_and_unclean_entry_stay_dirty_at_v_log_f32() {
        // v_mov_b32 v1, 0x00000001 ; denormal literal
        // v_log_f32 v2, v1         ; must stay dirty!
        // v_log_f32 v3, v0         ; entry input v0 must stay dirty!
        // s_endpgm
        let words = [
            (0x3f << 25) | (1 << 17) | (0x01 << 9) | 0xff,
            0x0000_0001,
            (0x3f << 25) | (2 << 17) | (0x27 << 9) | (256 + 1),
            (0x3f << 25) | (3 << 17) | (0x27 << 9) | (256 + 0),
            0xbf81_0000,
        ];
        let (_, fp) = build_and_analyze(&words);
        assert!(
            !fp.src_is_clean(0, 1, 0),
            "denormal literal must not be marked clean"
        );
        assert!(
            !fp.src_is_clean(0, 2, 0),
            "unproven entry VGPR must not be marked clean"
        );
    }

    #[test]
    fn max_with_positive_normal_constant_cleans_dirty_input() {
        // v_max_f32 v1, 1.0, v0 ; VOP2 op 0x10, vdst=1, vsrc1=0, src0=242 (1.0)
        // v_log_f32 v2, v1
        // s_endpgm
        let words = [
            (0x10 << 25) | (1 << 17) | (0 << 9) | 242,
            (0x3f << 25) | (2 << 17) | (0x27 << 9) | (256 + 1),
            0xbf81_0000,
        ];
        let (_, fp) = build_and_analyze(&words);
        assert!(
            fp.src_is_clean(0, 1, 0),
            "max(dirty, +1.0) is guaranteed >= +1.0 (non-denormal)"
        );
    }

    #[test]
    fn backward_no_flt_min_and_no_zero_sign_propagate_from_consumers() {
        // v_max_f32 v1, v0, v2     ; consumed only by v_cvt_u32_f32 -> both nfm & nzs!
        // v_cvt_u32_f32 v3, v1     ; VOP1 op 0x07
        // v_max_f32 v4, v0, v2     ; consumed by v_cvt_f16_f32 -> nfm only, NOT nzs!
        // v_cvt_f16_f32 v5, v4     ; VOP1 op 0x0a
        // v_max_f32 v6, v0, v2     ; exported raw -> neither nfm nor nzs!
        // exp mrt0, v3, v5, v6, v6 done
        // s_endpgm
        let words = [
            (0x10 << 25) | (1 << 17) | (2 << 9) | (256 + 0),
            (0x3f << 25) | (3 << 17) | (0x07 << 9) | (256 + 1),
            (0x10 << 25) | (4 << 17) | (2 << 9) | (256 + 0),
            (0x3f << 25) | (5 << 17) | (0x0a << 9) | (256 + 4),
            (0x10 << 25) | (6 << 17) | (2 << 9) | (256 + 0),
            0xf800_080f,
            0x0606_0503,
            0xbf81_0000,
        ];
        let (_, fp) = build_and_analyze(&words);
        assert!(fp.dst_no_flt_min(0, 0), "v_cvt_u32_f32 ignores FLT_MIN vs 0");
        assert!(
            fp.dst_no_zero_sign(0, 0),
            "v_cvt_u32_f32 ignores -0.0 vs +0.0"
        );
        assert!(fp.dst_no_flt_min(0, 2), "v_cvt_f16_f32 ignores FLT_MIN vs 0");
        assert!(
            !fp.dst_no_zero_sign(0, 2),
            "v_cvt_f16_f32 preserves sign of zero"
        );
        assert!(
            !fp.dst_no_flt_min(0, 4) && !fp.dst_no_zero_sign(0, 4),
            "raw export observes full bit pattern"
        );
    }

    #[test]
    fn denorm_mode_override_disables_forward_cleanliness() {
        // s_denorm_mode 3          ; SOPP op 0x25, imm 3
        // v_add_f32 v1, v0, 1.0
        // v_log_f32 v2, v1
        // s_endpgm
        let words = [
            0xbfa5_0003,
            (0x03 << 25) | (1 << 17) | (0 << 9) | 242,
            (0x3f << 25) | (2 << 17) | (0x27 << 9) | (256 + 1),
            0xbf81_0000,
        ];
        let (_, fp) = build_and_analyze(&words);
        assert!(
            !fp.src_is_clean(0, 2, 0),
            "s_denorm_mode must fail closed for forward cleanliness"
        );
    }
}
