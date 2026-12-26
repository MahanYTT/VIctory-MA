//! Dual-waterfall fusion for paired wide + narrow compute buffer fetches.
//!
//! Certain Wave32 compute shaders issue two back-to-back bindless buffer
//! waterfalls on the exact same descriptor index (`v<index>`), heap base
//! (`s<heap>`), and byte offset (`v<offset>`):
//!
//! 1. A wide waterfall (`first`) fetching three `buffer_load_dwordx4` chunks
//!    at offsets `0`, `16`, and `32` through the 6-op raw-buffer descriptor
//!    patchup.
//! 2. An `s_bitcmp0_b32` scalar flag guard (`guard`) that branches to `setup`
//!    and a narrow waterfall (`second`) fetching two `buffer_load_dword`
//!    dwords at offsets `56` and `48` from the very same descriptor.
//!
//! Running both waterfalls pays the descriptor load, 6-op patchup, and
//! per-lane `NonUniformResourceIndex` handle lookup twice whenever the flag
//! bit is set. Because the tested `flag` SGPR is invariant across `before`,
//! `first`, `guard`, and `setup`, we branch on `s_bitcmp0_b32` at the end of
//! `before`:
//!
//! - When the flag bit is clear (`SCC == 1`), execution runs an unchanged
//!   single-block `first_wide` waterfall (3 wide loads only, zero speculative
//!   loads).
//! - When the flag bit is set (`SCC == 0`), execution runs a single-block
//!   fused `first` waterfall carrying all 5 loads (`0, 16, 32` plus `56, 48`
//!   into two fresh scratch VGPRs `temp0, temp1`) under one `s_load_dwordx4`
//!   and one 6-op patchup, while `second` collapses into two `v_mov_b32`
//!   copies plus its closing `s_andn2_wrexec_b32` with no loop back-edge.
//!
//! Keeping both waterfalls as single-block loops guarantees that downstream
//! [`crate::resource::track`] proves both cleanly without splitting any
//! waterfall across multiple basic blocks.
//!
//! Controlled by `VICTORY_FUSE_WATERFALLS` (default ON unless `0`, `off`, or
//! `false`). Fails closed without mutating the program if any invariant does
//! not match 100%.

use crate::gfx10::{Encoding, Fields, Instruction, NULL, Operand};
use crate::ir::{self, Block, EXEC, Exit, Inst, Program, Reg};
use crate::native::HwStage;

/// `VICTORY_FUSE_WATERFALLS` (default on; `0`, `off`, or `false` disables).
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| super::lower::env_switch_on("VICTORY_FUSE_WATERFALLS"))
}

/// 128-bit SGPR bitset (`s0..=s127`).
#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct Sgprs(u128);

impl Sgprs {
    #[inline]
    fn has(self, code: u8) -> bool {
        code < 128 && (self.0 >> code) & 1 != 0
    }

    #[inline]
    fn insert(&mut self, code: u8) {
        if code < 128 {
            self.0 |= 1u128 << code;
        }
    }

    #[inline]
    fn pair(base: u8, wide: bool) -> Self {
        let mut s = Self::default();
        s.insert(base);
        if wide && let Some(hi) = base.checked_add(1) {
            s.insert(hi);
        }
        s
    }

    #[inline]
    fn or(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    fn overlaps(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }
}

struct Fetch {
    index: u8,
    heap: u8,
    offset: u8,
    descriptor: u8,
    remaining: u8,
    scratch: Sgprs,
}

fn scalar(reg: u8) -> Operand {
    Operand::Scalar {
        code: reg,
        dwords: 1,
    }
}

fn sop(i: &Inst, name: &str, reg: u8, operands: &[Operand]) -> bool {
    i.name() == name
        && matches!(&i.fields, Fields::Sop { dst: Some(d), src, .. } if *d == scalar(reg) && src.as_slice() == operands)
}

fn is_zero_or_carry_high(i: &Inst, reg: u8) -> bool {
    use Operand::Const;
    sop(i, "s_add_u32", reg, &[Const(128), Const(253)])
        || sop(i, "s_addc_u32", reg, &[Const(128), Const(128)])
        || sop(i, "s_mov_b32", reg, &[Const(128)])
}

/// Matches either the 18-inst wide waterfall (`wide = true`, offsets 0/16/32)
/// or the 15-inst narrow waterfall (`wide = false`, offsets 56/48) in IR form
/// (where `s_waitcnt` and `s_clause` have been dropped and `s_cbranch_scc1`
/// is the block's last instruction).
fn fetch(block: &Block, block_id: usize, wide: bool) -> Option<Fetch> {
    use Operand::{Const, Literal, Scalar};
    let Exit::Branch { taken, not_taken } = block.exit else {
        return None;
    };
    let ops = &block.insts;
    let expected_len = if wide { 18 } else { 15 };
    if taken != block_id || not_taken == block_id || ops.len() != expected_len {
        return None;
    }
    if ops.last()?.name() != "s_cbranch_scc1" {
        return None;
    }
    let Fields::Valu(read) = &ops[0].fields else {
        return None;
    };
    let [Operand::Vector { reg: index, .. }] = read.src.as_slice() else {
        return None;
    };
    let Scalar { code: key, .. } = read.dst? else {
        return None;
    };
    let Fields::Sop { src, .. } = &ops[2].fields else {
        return None;
    };
    let [Scalar { code: heap, .. }, _] = src.as_slice() else {
        return None;
    };
    let Fields::Smem {
        data: Some(Scalar {
            code: d,
            dwords: 4,
        }),
        base: Scalar {
            code: ptr,
            dwords: 2,
        },
        offset: 0,
        soffset: Scalar { code: NULL, .. },
        cache,
    } = ops[4].fields
    else {
        return None;
    };
    let wrexec_idx = if wide { 16 } else { 13 };
    let end = &ops[wrexec_idx];
    let remaining = *end.machine.words.first()? as u8;
    if key >= 106
        || *heap >= 106
        || remaining >= 106
        || d > 102
        || d & 3 != 0
        || ptr > 104
        || (d..d + 4).contains(&key)
        || (ptr..ptr + 2).contains(&key)
        || ops[0].name() != "v_readfirstlane_b32"
        || ops[0].machine.words.len() != 1
        || ops[1].machine.words.as_slice() != [0x7d24_0000 | u32::from(*index) << 9 | u32::from(key)]
        || !sop(&ops[2], "s_add_u32", ptr, &[scalar(*heap), scalar(key)])
        || !is_zero_or_carry_high(&ops[3], ptr + 1)
        || ops[4].name() != "s_load_dwordx4"
        || cache != Default::default()
        || !sop(&ops[5], "s_bfe_u32", key, &[scalar(d + 1), Literal(0x000e_0010)])
        || !sop(&ops[6], "s_max_u32", key, &[scalar(key), Const(129)])
        || !sop(&ops[7], "s_and_b32", d + 3, &[scalar(d + 3), Literal(0xcfff_ffff)])
        || !sop(&ops[8], "s_mul_i32", d + 2, &[scalar(d + 2), scalar(key)])
        || !sop(&ops[9], "s_or_b32", d + 3, &[scalar(d + 3), Literal(0x3000_0000)])
        || !sop(&ops[10], "s_and_b32", d + 1, &[scalar(d + 1), Literal(0xc000_ffff)])
        || !sop(end, "s_andn2_wrexec_b32", remaining, &[scalar(remaining)])
    {
        return None;
    }
    if wide
        && (!sop(&ops[14], "s_mov_b32", ptr, &[scalar(*heap)])
            || !sop(&ops[15], "s_mov_b32", ptr + 1, &[Const(128)]))
    {
        return None;
    }
    let offset = *ops[11].machine.words.get(1)? as u8;
    let (opcode, offsets): (u32, &[u32]) = if wide {
        (0xe038_1000, &[0, 16, 32])
    } else {
        (0xe030_1000, &[56, 48])
    };
    for (load, &at) in ops[11..].iter().zip(offsets) {
        let [op, args] = load.machine.words.as_slice() else {
            return None;
        };
        let out = (args >> 8) as u8;
        if *op != opcode | at
            || args & !0xff00 != 0x8000_0000 | u32::from(d) << 14 | u32::from(offset)
            || (out..=out.saturating_add(if wide { 3 } else { 0 })).contains(index)
            || (wide && (out..=out.saturating_add(3)).contains(&offset))
            || (at == 56 && out == offset)
        {
            return None;
        }
    }
    let scratch = Sgprs::pair(key, false)
        .or(Sgprs::pair(ptr, true))
        .or(Sgprs::pair(d, true))
        .or(Sgprs::pair(d + 2, true));
    if scratch.has(*heap) || scratch.has(remaining) || *heap == remaining {
        return None;
    }
    Some(Fetch {
        index: *index,
        heap: *heap,
        offset,
        descriptor: d,
        remaining,
        scratch,
    })
}

fn sgpr_writes(inst: &Inst) -> Sgprs {
    let mut out = Sgprs::default();
    for &(r, _) in &inst.writes {
        if let Reg::S(c) = r {
            out.insert(c);
        }
    }
    out
}

fn writes_any_vgpr(inst: &Inst, inputs: &[bool; 256]) -> bool {
    inst.writes
        .iter()
        .any(|&(r, _)| matches!(r, Reg::V(v) if inputs[usize::from(v)]))
}

fn intervening_writes(inst: &Inst, inputs: &[bool; 256]) -> Option<Sgprs> {
    let name = inst.name();
    if !matches!(inst.fields, Fields::Valu(_))
        && !matches!(
            name,
            "s_mov_b32"
                | "s_bitcmp0_b32"
                | "s_and_b32"
                | "s_or_b32"
                | "s_load_dwordx4"
                | "s_buffer_load_dwordx8"
                | "buffer_load_dword"
                | "buffer_load_dwordx2"
                | "buffer_load_dwordx3"
        )
    {
        return None;
    }
    if matches!(inst.fields, Fields::Buffer { tfe: true, .. }) || writes_any_vgpr(inst, inputs) {
        return None;
    }
    Some(sgpr_writes(inst))
}

/// Backward liveness of machine SGPRs (`s0..=s127`) at the entry of each block.
fn sgpr_live_in(p: &Program) -> Vec<Sgprs> {
    let n = p.blocks.len();
    let mut gen_set = vec![Sgprs::default(); n];
    let mut kill = vec![Sgprs::default(); n];
    for (b, block) in p.blocks.iter().enumerate() {
        let mut def = Sgprs::default();
        let mut used = Sgprs::default();
        for inst in &block.insts {
            for &(r, _) in &inst.reads {
                if let Reg::S(c) = r
                    && !def.has(c)
                {
                    used.insert(c);
                }
            }
            for &(r, _) in &inst.writes {
                if let Reg::S(c) = r {
                    def.insert(c);
                }
            }
        }
        gen_set[b] = used;
        kill[b] = def;
    }
    let mut live_in = vec![Sgprs::default(); n];
    loop {
        let mut changed = false;
        for b in (0..n).rev() {
            let mut out = Sgprs::default();
            for s in p.blocks[b].exit.successors() {
                if s < n {
                    out = out.or(live_in[s]);
                }
            }
            let next = gen_set[b].or(Sgprs(out.0 & !kill[b].0));
            if next != live_in[b] {
                live_in[b] = next;
                changed = true;
            }
        }
        if !changed {
            return live_in;
        }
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

fn next_free_vgpr(p: &Program) -> u16 {
    let mut next = p.vgprs;
    for &(r, _) in &p.inputs {
        if let Reg::V(v) = r {
            next = next.max(u16::from(v) + 1);
        }
    }
    for block in &p.blocks {
        for phi in &block.phis {
            if let Reg::V(v) = phi.reg {
                next = next.max(u16::from(v) + 1);
            }
        }
        for inst in &block.insts {
            for &(r, _) in inst.reads.iter().chain(&inst.writes) {
                if let Reg::V(v) = r {
                    next = next.max(u16::from(v) + 1);
                }
            }
        }
    }
    next
}

struct Pair {
    before: usize,
    first: usize,
    guard: usize,
    second: usize,
    after: usize,
    test: Instruction,
    descriptor: u8,
}

fn find_pair(p: &Program, first: usize, live_in: &mut Option<Vec<Sgprs>>) -> Option<Pair> {
    let blocks = &p.blocks;
    let wide = fetch(&blocks[first], first, true)?;
    let Exit::Branch {
        not_taken: guard_id,
        ..
    } = blocks[first].exit
    else {
        return None;
    };
    // `first` must have exactly two predecessors: one unique entry `before` and its self-loop.
    let mut non_self = blocks[first].preds.iter().copied().filter(|&q| q != first);
    let before_id = non_self.next()?;
    if non_self.next().is_some() {
        return None;
    }
    let before = blocks.get(before_id)?;
    let guard = blocks.get(guard_id)?;
    let Exit::Branch { taken, not_taken } = guard.exit else {
        return None;
    };
    if guard.insts.last()?.name() != "s_cbranch_scc0" {
        return None;
    }
    let setup = blocks.get(taken)?;
    let Exit::Jump(second) = setup.exit else {
        return None;
    };
    let narrow = fetch(blocks.get(second)?, second, false)?;
    let Exit::Branch {
        not_taken: after, ..
    } = blocks[second].exit
    else {
        return None;
    };

    // Ensure all five structural blocks are distinct and single-entry as expected.
    if taken == not_taken
        || !matches!(before.exit, Exit::Jump(t) if t == first)
        || guard_id == before_id
        || taken == before_id
        || taken == first
        || taken == guard_id
        || second == before_id
        || second == first
        || second == guard_id
        || second == taken
        || wide.index != narrow.index
        || wide.heap != narrow.heap
        || wide.offset != narrow.offset
    {
        return None;
    }
    if guard.preds.as_slice() != [first] || setup.preds.as_slice() != [guard_id] {
        return None;
    }
    if !blocks[second]
        .preds
        .iter()
        .all(|&q| q == taken || q == second)
    {
        return None;
    }

    // Find the `s_bitcmp0_b32 flag, bit` that feeds `guard`'s `s_cbranch_scc0`.
    let guard_body = &guard.insts[..guard.insts.len() - 1];
    let test = guard_body
        .iter()
        .rev()
        .find(|i| i.write(Reg::Scc).is_some())?;
    if test.name() != "s_bitcmp0_b32" {
        return None;
    }
    let Fields::Sop { src, .. } = &test.fields else {
        return None;
    };
    let [Operand::Scalar { code: flag, .. }, Operand::Const(128..=159)] = src.as_slice() else {
        return None;
    };

    // `guard` must restore `exec_lo` from `saved` (`s_mov_b32 exec_lo, s<saved>`).
    let restore = guard_body
        .iter()
        .find(|i| i.machine.words.len() == 1 && (i.machine.words[0] & !0xff) == 0xbefe_0300)?;
    let saved = restore.machine.words[0] as u8;
    if saved >= 106
        || *flag >= 106
        || wide.scratch.has(saved)
        || wide.scratch.has(*flag)
        || [saved, *flag].contains(&wide.remaining)
    {
        return None;
    }

    // `before` must set `exec_lo = saved` and arm `wide.remaining = exec_lo` without
    // subsequently mutating `exec_lo` or `saved`.
    let start = before
        .insts
        .iter()
        .rposition(|i| i.machine.words == restore.machine.words)?;
    let mut armed = false;
    for i in &before.insts[start + 1..] {
        let s = sgpr_writes(i);
        if s.has(EXEC) || s.has(saved) {
            return None;
        }
        if s.has(wide.remaining) {
            armed = sop(i, "s_mov_b32", wide.remaining, &[scalar(EXEC)]);
        }
    }
    if !armed {
        return None;
    }

    // Intervening instructions (`guard_body` + `setup`) must preserve `index`, `offset`,
    // `heap`, `flag`, `saved`, restore `exec_lo` exactly once, and arm `narrow.remaining`.
    let mut restored = false;
    let mut ready = false;
    let mut inputs = [false; 256];
    inputs[usize::from(wide.index)] = true;
    inputs[usize::from(wide.offset)] = true;
    for i in guard_body.iter().chain(&setup.insts) {
        let s = intervening_writes(i, &inputs)?;
        if s.has(EXEC) {
            if i.machine.words != restore.machine.words || restored {
                return None;
            }
            restored = true;
        }
        if s.has(narrow.remaining) {
            ready = restored && sop(i, "s_mov_b32", narrow.remaining, &[scalar(EXEC)]);
        }
        if s.has(wide.heap) || s.has(*flag) || s.has(saved) {
            return None;
        }
    }
    if !ready {
        return None;
    }

    // None of `narrow.scratch` may be live after `second`.
    let live_in = live_in.get_or_insert_with(|| sgpr_live_in(p));
    let needed = *live_in.get(after)?;
    if narrow.scratch.overlaps(needed) {
        return None;
    }

    Some(Pair {
        before: before_id,
        first,
        guard: guard_id,
        second,
        after,
        test: test.machine.clone(),
        descriptor: wide.descriptor,
    })
}

/// Attempts to fuse a paired wide + narrow compute waterfall in `p`.
/// Returns `Some(fused)` on a verified match, or `None` without modifying `p`.
pub(crate) fn try_fuse(stage: HwStage, p: &Program) -> Option<Program> {
    if !enabled() {
        return None;
    }
    try_fuse_unchecked(stage, p)
}

fn try_fuse_unchecked(stage: HwStage, p: &Program) -> Option<Program> {
    if stage != HwStage::Cs || p.wave64 || p.blocks.len() < 4 {
        return None;
    }
    // Cheap O(B) pre-filter: the wide waterfall `first` is always an 18-inst
    // self-loop ending in `s_cbranch_scc1`. Skip scanning every instruction of
    // every Wave32 compute shader when no such block exists.
    let has_wide_candidate = p.blocks.iter().enumerate().any(|(id, b)| {
        matches!(b.exit, Exit::Branch { taken, not_taken } if taken == id && not_taken != id)
            && b.insts.len() == 18
            && b.insts.last().is_some_and(|i| i.name() == "s_cbranch_scc1")
    });
    if !has_wide_candidate
        || uses_dynamic_vgprs(p)
        || p.blocks.iter().any(|b| b.exit == Exit::Indirect)
    {
        return None;
    }
    let temp_base = next_free_vgpr(p);
    if temp_base > 254 {
        return None;
    }
    let mut live_in = None;
    let pair = (0..p.blocks.len()).find_map(|id| find_pair(p, id, &mut live_in))?;

    let new_vgprs = temp_base + 2;
    let temp0 = temp_base as u8;
    let temp1 = (temp_base + 1) as u8;

    let mut bumped = p.clone();
    bumped.vgprs = new_vgprs;
    ir::rebuilt(&bumped, |blocks| {
        let first_wide_id = blocks.len();
        let mut first_wide = blocks[pair.first].clone();
        first_wide.exit = Exit::Branch {
            taken: first_wide_id,
            not_taken: pair.guard,
        };
        blocks.push(first_wide);

        // Extract the two narrow `buffer_load_dword` loads (indices 11, 12) and the
        // closing `s_andn2_wrexec_b32` (index 13) from `second`.
        let load0_orig = blocks[pair.second].insts[11].machine.clone();
        let load1_orig = blocks[pair.second].insts[12].machine.clone();
        let advance = blocks[pair.second].insts[13].clone();

        let mut fused_loads = Vec::with_capacity(2);
        let mut tail_insts = Vec::with_capacity(3);
        for (orig, temp) in [(load0_orig, temp0), (load1_orig, temp1)] {
            let args = orig.words[1];
            let dest = (args >> 8) & 0xff;
            let mut fused_load = orig;
            fused_load.words[1] =
                0x8000_0000 | u32::from(pair.descriptor) << 14 | u32::from(temp) << 8 | (args & 0xff);
            let load_inst = ir::inst_of(fused_load, false, new_vgprs)
                .map_err(|_| "fusing narrow buffer load")?
                .ok_or("narrow buffer load dropped")?;
            fused_loads.push(load_inst);

            let mov_machine = Instruction {
                offset: blocks[pair.second].offset,
                encoding: Encoding::Vop1,
                opcode: 1,
                words: vec![0x7e00_0300 | dest << 17 | u32::from(temp)],
            };
            let mov_inst = ir::inst_of(mov_machine, false, new_vgprs)
                .map_err(|_| "building fused v_mov_b32")?
                .ok_or("v_mov_b32 dropped")?;
            tail_insts.push(mov_inst);
        }
        tail_insts.push(advance);

        // Splice both narrow loads into `first` right after the 3 wide loads (index 14),
        // keeping `first` a single-block self-loop waterfall.
        blocks[pair.first].insts.splice(14..14, fused_loads);

        // Collapse `second` into straight-line copies + `s_andn2_wrexec_b32` -> `after`.
        blocks[pair.second].insts = tail_insts;
        blocks[pair.second].exit = Exit::Jump(pair.after);

        // Guard entry to `first` vs `first_wide` in `before` using the invariant `test`.
        let test_inst = ir::inst_of(pair.test, false, new_vgprs)
            .map_err(|_| "building pre-waterfall bit test")?
            .ok_or("bit test dropped")?;
        let branch_machine = Instruction {
            offset: blocks[pair.before].offset,
            encoding: Encoding::Sopp,
            opcode: 0x005, // s_cbranch_scc1
            words: vec![0xbf85_0000],
        };
        let branch_inst = ir::inst_of(branch_machine, false, new_vgprs)
            .map_err(|_| "building pre-waterfall branch")?
            .ok_or("branch dropped")?;
        if blocks[pair.before]
            .insts
            .last()
            .is_some_and(|i| i.name() == "s_branch")
        {
            blocks[pair.before].insts.pop();
        }
        blocks[pair.before].insts.push(test_inst);
        blocks[pair.before].insts.push(branch_inst);
        blocks[pair.before].exit = Exit::Branch {
            taken: first_wide_id,
            not_taken: pair.first,
        };
        Ok(())
    })
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::{RootParam, RootType};

    /// Builds a synthetic Wave32 compute shader matching the wide + guarded narrow
    /// dual-waterfall shape, with optional variations for negative tests.
    fn dual_waterfall_program(
        high_word: u32,
        narrow_offset_vgpr: u8,
        narrow_offsets: [u32; 2],
        use_narrow_scratch_after: bool,
    ) -> Program {
        // Registers:
        //   s0  = resource heap base
        //   s1  = flag (tested with s_bitcmp0_b32 s1, 0)
        //   s2  = saved exec
        //   s3  = wide.remaining / narrow.remaining
        //   s4  = key
        //   s6..s7  = ptr
        //   s8..s11 = descriptor
        //   v0  = index
        //   v1  = offset
        //   v4..v15 = wide load destinations (3 x dwordx4)
        //   v16, v17 = narrow load destinations
        let mut w: Vec<u32> = Vec::new();
        // Block 0 (`before`):
        w.extend_from_slice(&[
            0xbe82_037e, // s_mov_b32 s2, exec_lo (save exec)
            0xbefe_0302, // s_mov_b32 exec_lo, s2 (restore marker)
            0xbe83_037e, // s_mov_b32 s3, exec_lo (arm wide.remaining)
        ]);

        // Block 1 (`first`, wide waterfall):
        let first_at = w.len();
        w.extend_from_slice(&[
            0x7e08_0500,              // v_readfirstlane_b32 s4, v0
            0x7d24_0004,              // v_cmpx_eq_i32 s4, v0
            0x8006_0400,              // s_add_u32 s6, s0, s4
            high_word,                // s_addc_u32 s7, 0, 0 or s_add_u32 s7, 0, scc
            0xf408_0203, 0xfa00_0000, // s_load_dwordx4 s[8:11], s[6:7], 0
            0xbf8c_c07f,              // s_waitcnt lgkmcnt(0)
            0x9384_ff09, 0x000e_0010, // s_bfe_u32 s4, s9, 0x000e0010
            0x8484_8104,              // s_max_u32 s4, s4, 1
            0x870b_ff0b, 0xcfff_ffff, // s_and_b32 s11, s11, 0xcfffffff
            0x930a_040a,              // s_mul_i32 s10, s10, s4
            0x880b_ff0b, 0x3000_0000, // s_or_b32  s11, s11, 0x30000000
            0x8709_ff09, 0xc000_ffff, // s_and_b32 s9, s9, 0xc000ffff
            0xe038_1000, 0x8002_0401, // buffer_load_dwordx4 v[4:7],   v1, s[8:11], 0 offen offset:0
            0xe038_1010, 0x8002_0801, // buffer_load_dwordx4 v[8:11],  v1, s[8:11], 0 offen offset:16
            0xe038_1020, 0x8002_0c01, // buffer_load_dwordx4 v[12:15], v1, s[8:11], 0 offen offset:32
            0xbe86_0300,              // s_mov_b32 s6, s0
            0xbe87_0380,              // s_mov_b32 s7, 0
            0xbe83_4703,              // s_andn2_wrexec_b32 s3, s3
        ]);
        let rel_first = (first_at as i32) - (w.len() as i32 + 1);
        w.push(0xbf85_0000 | (rel_first as u16 as u32)); // s_cbranch_scc1 first

        // Block 2 (`guard`):
        w.extend_from_slice(&[
            0xbefe_0302, // s_mov_b32 exec_lo, s2
            0xbf0c_8001, // s_bitcmp0_b32 s1, 0 (SOPC op 0x0c, ssrc0=1, ssrc1=128)
        ]);
        let branch_guard_at = w.len();
        w.push(0xbf84_0000); // s_cbranch_scc0 setup (patched below)

        // Block 3 (`not_taken`, skip path):
        w.push(0xbf81_0000); // s_endpgm

        // Block 4 (`setup`):
        let setup_at = w.len();
        let rel_guard = (setup_at as i32) - (branch_guard_at as i32 + 1);
        w[branch_guard_at] = 0xbf84_0000 | (rel_guard as u16 as u32);
        w.push(0xbe83_037e); // s_mov_b32 s3, exec_lo (arm narrow.remaining)

        // Block 5 (`second`, narrow waterfall):
        let second_at = w.len();
        let arg0 = 0x8002_1000 | u32::from(narrow_offset_vgpr);
        let arg1 = 0x8002_1100 | u32::from(narrow_offset_vgpr);
        w.extend_from_slice(&[
            0x7e08_0500,              // v_readfirstlane_b32 s4, v0
            0x7d24_0004,              // v_cmpx_eq_i32 s4, v0
            0x8006_0400,              // s_add_u32 s6, s0, s4
            high_word,                // s_addc_u32 s7, 0, 0 or s_add_u32 s7, 0, scc
            0xf408_0203, 0xfa00_0000, // s_load_dwordx4 s[8:11], s[6:7], 0
            0xbf8c_c07f,              // s_waitcnt lgkmcnt(0)
            0x9384_ff09, 0x000e_0010, // s_bfe_u32 s4, s9, 0x000e0010
            0x8484_8104,              // s_max_u32 s4, s4, 1
            0x870b_ff0b, 0xcfff_ffff, // s_and_b32 s11, s11, 0xcfffffff
            0x930a_040a,              // s_mul_i32 s10, s10, s4
            0x880b_ff0b, 0x3000_0000, // s_or_b32  s11, s11, 0x30000000
            0x8709_ff09, 0xc000_ffff, // s_and_b32 s9, s9, 0xc000ffff
            0xe030_1000 | narrow_offsets[0], arg0, // buffer_load_dword v16, v<off>, s[8:11], 0 offen
            0xe030_1000 | narrow_offsets[1], arg1, // buffer_load_dword v17, v<off>, s[8:11], 0 offen
            0xbe83_4703,              // s_andn2_wrexec_b32 s3, s3
        ]);
        let rel_second = (second_at as i32) - (w.len() as i32 + 1);
        w.push(0xbf85_0000 | (rel_second as u16 as u32)); // s_cbranch_scc1 second

        // Block 6 (`after`):
        if use_narrow_scratch_after {
            w.push(0xbe85_0308); // s_mov_b32 s5, s8 (reads narrow descriptor scratch s8!)
        }
        w.push(0xbf81_0000); // s_endpgm

        let bytes: Vec<u8> = w.into_iter().flat_map(u32::to_le_bytes).collect();
        ir::build(&bytes, false, 20).unwrap()
    }

    #[test]
    fn fuses_matching_dual_waterfall_and_proves_downstream_resources() {
        // Carry form `s_addc_u32 s7, 0, 0` (0x8207_8080), verified end-to-end through
        // `structure::structure` and `resource::track`.
        let p = dual_waterfall_program(0x8207_8080, 1, [56, 48], false);
        let fused = try_fuse_unchecked(HwStage::Cs, &p).expect("matching dual waterfall fuses");

        // Block 1 (`first_fused`) now carries all 5 buffer loads in one single-block loop.
        let loads_in_first = fused.blocks[1]
            .insts
            .iter()
            .filter(|i| i.name().starts_with("buffer_load_"))
            .count();
        assert_eq!(loads_in_first, 5);
        assert!(matches!(fused.blocks[1].exit, Exit::Branch { taken: 1, .. }));

        // Block 5 (`second`) is no longer a waterfall loop: just 2 moves + wrexec + Jump.
        assert!(matches!(fused.blocks[5].exit, Exit::Jump(6)));
        assert_eq!(fused.blocks[5].insts.len(), 3);
        assert_eq!(fused.blocks[5].insts[0].name(), "v_mov_b32");
        assert_eq!(fused.blocks[5].insts[1].name(), "v_mov_b32");
        assert_eq!(fused.blocks[5].insts[2].name(), "s_andn2_wrexec_b32");

        // Structurisation and resource tracking must prove every waterfall cleanly!
        let st = crate::structure::structure(&fused).unwrap();
        let layout = [RootParam {
            root: RootType::ResourceHeap,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }];
        let res = crate::resource::track(&fused, &layout, HwStage::Cs, Some(&st)).unwrap();
        // Both `first_fused` (5 loads) and `first_wide` (3 loads) share single-block waterfalls
        // with zero residual waterfall in `second`.
        assert_eq!(res.descriptors.len(), 8);
        assert_eq!(res.patched_raw.len(), 8);
        assert_eq!(res.waterfall.compares.len(), 2);
        assert_eq!(res.waterfall.reads.len(), 2);

        // Also accept `s_add_u32 s7, 0, scc` (0x8007_fd80).
        let p_scc = dual_waterfall_program(0x8007_fd80, 1, [56, 48], false);
        assert!(try_fuse_unchecked(HwStage::Cs, &p_scc).is_some());
    }

    #[test]
    fn skips_fusion_on_mismatched_offset_vgpr_offsets_live_scratch_or_stage() {
        // Mismatched offset VGPR (`v2` vs `v1`).
        let bad_vgpr = dual_waterfall_program(0x8207_8080, 2, [56, 48], false);
        assert!(try_fuse_unchecked(HwStage::Cs, &bad_vgpr).is_none());

        // Mismatched narrow offsets (`[60, 48]` instead of `[56, 48]`).
        let bad_offsets = dual_waterfall_program(0x8207_8080, 1, [60, 48], false);
        assert!(try_fuse_unchecked(HwStage::Cs, &bad_offsets).is_none());

        // Narrow scratch SGPR (`s8`) still live after `second` must fail closed.
        let live_scratch = dual_waterfall_program(0x8207_8080, 1, [56, 48], true);
        assert!(try_fuse_unchecked(HwStage::Cs, &live_scratch).is_none());

        // Non-compute stage must fail closed.
        let good = dual_waterfall_program(0x8207_8080, 1, [56, 48], false);
        assert!(try_fuse_unchecked(HwStage::Ps, &good).is_none());
    }
}
