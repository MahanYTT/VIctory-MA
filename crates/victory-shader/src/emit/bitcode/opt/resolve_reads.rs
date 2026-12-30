//! Late read-path simplifications for Blackwell (`sm_120`):
//! - `share_clamp_room`: `min(min(x, R) + s, R) -> min(x, R - s) + s` when a
//!   descriptor shift serves multiple guest addresses (`0 <= s <= R`).
//! - `merge_read_rows`: dominating `cbufferLoadLegacy` reuse across write-free
//!   regions after rematerialization.
//! - `coalesce_late_raw_loads`: late gap-free raw SRV load widening preserving
//!   shifted SSA bases.

use std::collections::HashMap;

use super::*;
use crate::emit::shader::CONSTANTS_REACH as REACH;

const _: () = assert!(REACH <= u32::MAX as u64 / 2);
const RAW_RUN_LIMIT: u64 = 0x7FFF_FFB0;

impl Module {
    fn add_operands_pair(&self, v: V) -> Option<(V, V)> {
        let &Op::Bin(Bin::Add, a, b) = self.op_of(v)? else {
            return None;
        };
        Some((a, b))
    }

    fn shifted_clamp(&self, id: u32) -> Option<(V, V)> {
        let (arg, REACH) = self.umin_limit(&self.insts[id as usize].op)? else {
            return None;
        };
        let (a, b) = self.add_operands_pair(arg)?;
        for (clamp, shift) in [(a, b), (b, a)] {
            if let Some((x, REACH)) = self.op_of(clamp).and_then(|op| self.umin_limit(op))
                && self.unsigned_max(shift, 32, 5) <= REACH
            {
                return Some((x, shift));
            }
        }
        None
    }

    fn share_clamp_room(&mut self, min_uses: usize) -> bool {
        let mut changed = false;
        let mut sites: HashMap<u32, (V, V)> = HashMap::new();
        let mut shifts: HashMap<V, usize> = HashMap::new();
        for b in 0..self.blocks.len() {
            sites.clear();
            shifts.clear();
            for &id in &self.blocks[b].body {
                if let Some((x, shift)) = self.shifted_clamp(id) {
                    sites.insert(id, (x, shift));
                    *shifts.entry(shift).or_insert(0usize) += 1;
                }
            }
            if sites.is_empty() || shifts.values().all(|&n| n < min_uses) {
                continue;
            }
            let body = std::mem::take(&mut self.blocks[b].body);
            self.blocks[b].body.reserve(body.len());
            for id in body {
                if let Some(&(x, shift)) = sites.get(&id)
                    && shifts[&shift] >= min_uses
                {
                    let Op::Call(f, args) = &self.insts[id as usize].op else {
                        unreachable!()
                    };
                    let (f, code) = (V::Func(*f), args[0]);
                    let limit = self.i32(REACH as u32);
                    let room = self.bin(b, Bin::Sub, limit, shift);
                    let capped = self.call(b, f, vec![code, x, room]);
                    self.insts[id as usize].op = Op::Bin(Bin::Add, capped, shift);
                    changed = true;
                }
                self.blocks[b].body.push(id);
            }
        }
        if changed {
            let cfg = OptConfig {
                cse: CseScope::AllCrossBlock,
                dom_loads: false,
                hoist_heap_handles: false,
                licm: LicmMode::None,
                descriptors: DescMode::None,
                sink_remat: SinkRematMode::None,
                wide_shifted_loads: false,
            };
            self.merge(REUSE, cfg);
            self.drop_dead();
        }
        changed
    }

    fn merge_read_rows(&mut self) -> bool {
        let tree = self.dominator_tree();
        let effects = self.effects();
        let regions = self.memory_regions(&tree, &effects);
        let mut seen: HashMap<(usize, u32, &[V]), (usize, u32)> = HashMap::new();
        let mut repl = vec![None; self.insts.len()];
        let mut changed = false;
        for &b in &tree.order {
            let mut region = regions[b];
            for &id in &self.blocks[b].body {
                if self.class(&effects, id) == Effect::Writes {
                    region = self.blocks.len() + id as usize;
                    continue;
                }
                let Op::Call(f, args) = &self.insts[id as usize].op else {
                    continue;
                };
                if !self.func_name(*f).starts_with("dx.op.cbufferLoadLegacy.") {
                    continue;
                }
                let key = (region, *f, args.as_slice());
                if let Some(&(block, first)) = seen.get(&key)
                    && tree.dominates(block, b)
                {
                    repl[id as usize] = Some(V::Inst(first));
                    changed = true;
                } else {
                    seen.insert(key, (b, id));
                }
            }
        }
        if changed {
            self.rewrite_values(&repl);
            let cfg = OptConfig {
                cse: CseScope::AllCrossBlock,
                dom_loads: false,
                hoist_heap_handles: false,
                licm: LicmMode::None,
                descriptors: DescMode::None,
                sink_remat: SinkRematMode::None,
                wide_shifted_loads: false,
            };
            self.merge(REUSE, cfg);
            self.drop_dead();
        }
        changed
    }

    fn late_raw_addr_base_offset(&self, v: V) -> Option<(Option<V>, u32)> {
        if let Some((32, k)) = self.int_k(v) {
            return Some((None, k as u32));
        }
        if let V::Inst(id) = v {
            match &self.insts[id as usize].op {
                Op::Bin(Bin::Add, a, b) => {
                    if let Some((32, k)) = self.int_k(*b) {
                        return Some((Some(*a), k as u32));
                    }
                    if let Some((32, k)) = self.int_k(*a) {
                        return Some((Some(*b), k as u32));
                    }
                }
                Op::Bin(Bin::Or, a, b) => {
                    let (base, k) = if let Some((32, k)) = self.int_k(*b) {
                        (*a, k as u32)
                    } else if let Some((32, k)) = self.int_k(*a) {
                        (*b, k as u32)
                    } else {
                        return Some((Some(v), 0));
                    };
                    if k == 0 || self.even_low_bits(base, 8) >= (32 - k.leading_zeros()) {
                        return Some((Some(base), k));
                    }
                }
                _ => {}
            }
        }
        Some((Some(v), 0))
    }

    /// Late gap-free raw SRV load widening preserving complete shifted SSA bases.
    fn coalesce_late_raw_loads(&mut self) -> bool {
        let mut repl_extract: HashMap<(u32, u32), (V, u32)> = HashMap::new();
        let mut only_extract_uses = vec![true; self.insts.len()];
        for blk in &self.blocks {
            for &p in &blk.phis {
                for_each_operand(&self.insts[p as usize].op, |v| {
                    if let V::Inst(id) = v {
                        only_extract_uses[id as usize] = false;
                    }
                });
            }
            for &id in &blk.body {
                if let Op::Extract(v @ V::Inst(_), lane @ 0..=3) = self.insts[id as usize].op
                    && self
                        .raw_read_args(v)
                        .is_some_and(|(_, _, width)| lane < width)
                {
                    continue;
                }
                for_each_operand(&self.insts[id as usize].op, |v| {
                    if let V::Inst(src) = v {
                        only_extract_uses[src as usize] = false;
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(id), _, _)) = blk.term {
                only_extract_uses[id as usize] = false;
            }
        }
        let effects = self.effects();
        let i32_ty = self.int(32);
        let mut def_block = vec![usize::MAX; self.insts.len()];
        let mut def_pos = vec![usize::MAX; self.insts.len()];
        for (b, blk) in self.blocks.iter().enumerate() {
            for &p in &blk.phis {
                def_block[p as usize] = b;
            }
            for (pos, &id) in blk.body.iter().enumerate() {
                def_block[id as usize] = b;
                def_pos[id as usize] = pos;
            }
        }
        let is_before = |v: V, b: usize, pos: usize| -> bool {
            let V::Inst(id) = v else {
                return true;
            };
            (id as usize) < def_block.len()
                && (def_block[id as usize] != b || def_pos[id as usize] < pos)
        };

        #[derive(Clone, Copy)]
        struct Candidate {
            pos: usize,
            inst: u32,
            handle: V,
            base: Option<V>,
            off: u32,
            width: u32,
            addr: V,
        }

        let mut any_changed = false;
        let num_blocks = self.blocks.len();
        for b in 0..num_blocks {
            let body_len = self.blocks[b].body.len();
            let mut region_id = 0usize;
            let mut by_key_order: Vec<(usize, V, Option<V>, u32)> = Vec::new();
            let mut by_key: HashMap<(usize, V, Option<V>, u32), Vec<Candidate>> = HashMap::new();
            for pos in 0..body_len {
                let id = self.blocks[b].body[pos];
                if self.class(&effects, id) == Effect::Writes {
                    region_id += 1;
                    continue;
                }
                let Some((f, args, _)) = self.raw_srv_load(id) else {
                    continue;
                };
                if !matches!(
                    self.func_name(f),
                    "dx.op.rawBufferLoad.f32" | "dx.op.rawBufferLoad.i32"
                ) || !only_extract_uses[id as usize]
                {
                    continue;
                }
                let [_, handle, index, elem_off, mask_v, align_v] = args else {
                    continue;
                };
                if !matches!(
                    elem_off,
                    V::Const(c) if matches!(self.consts[*c as usize].1, Const::Undef)
                ) || self.int_k(*align_v) != Some((32, 4))
                {
                    continue;
                }
                let Some((8, mask_bits)) = self.int_k(*mask_v) else {
                    continue;
                };
                let width = match mask_bits {
                    1 => 1,
                    3 => 2,
                    7 => 3,
                    _ => continue,
                };
                let Some((base, off)) = self.late_raw_addr_base_offset(*index) else {
                    continue;
                };
                if base.is_some() && off >= 0x1000_0000 {
                    continue;
                }
                let key = (region_id, *handle, base, f);
                by_key
                    .entry(key)
                    .or_insert_with(|| {
                        by_key_order.push(key);
                        Vec::new()
                    })
                    .push(Candidate {
                        pos,
                        inst: id,
                        handle: *handle,
                        base,
                        off,
                        width,
                        addr: *index,
                    });
            }
            if by_key.is_empty() {
                continue;
            }
            let mut removed = vec![false; body_len];
            let mut insertions: Vec<(usize, u32)> = Vec::new();
            for key in by_key_order {
                let Some(mut cands) = by_key.remove(&key) else {
                    continue;
                };
                let (_, _, base, _) = key;
                if cands.len() < 2 {
                    continue;
                }
                cands.sort_by_key(|c| (c.off, std::cmp::Reverse(c.width), c.pos));
                let mut i = 0;
                while i < cands.len() {
                    let run_start = cands[i].off;
                    if !run_start.is_multiple_of(4) {
                        i += 1;
                        continue;
                    }
                    let mut run = vec![cands[i]];
                    let start = u64::from(run_start);
                    let mut cur_end = start + 4 * u64::from(cands[i].width);
                    let mut j = i + 1;
                    while j < cands.len() && cur_end - start < 16 {
                        let off = u64::from(cands[j].off);
                        let new_end = off + 4 * u64::from(cands[j].width);
                        if off == cur_end && (off - start).is_multiple_of(4) && new_end - start <= 16
                        {
                            cur_end = new_end;
                            run.push(cands[j]);
                            j += 1;
                        } else if off < cur_end {
                            j += 1;
                        } else {
                            break;
                        }
                    }
                    let total_dwords = ((cur_end - start) / 4) as u32;
                    let span = 4 * (total_dwords - 1);
                    let no_wrap = match base {
                        Some(v) => {
                            let hi = self
                                .unsigned_max(v, 32, 8)
                                .min(u64::from(self.u32_max_bound(v, 8).unwrap_or(u32::MAX)));
                            hi + start + u64::from(span) <= RAW_RUN_LIMIT
                        }
                        None => start + u64::from(span) <= RAW_RUN_LIMIT,
                    };
                    if run.len() < 2 || !no_wrap {
                        i += 1;
                        continue;
                    }
                    i = j;
                    let first_pos = run.iter().map(|c| c.pos).min().unwrap();
                    let min_cand = run[0];
                    if !is_before(min_cand.handle, b, first_pos) {
                        continue;
                    }
                    if let Some(base) = min_cand.base
                        && !is_before(base, b, first_pos)
                    {
                        continue;
                    }
                    let wide_mask = self.i8(((1u32 << total_dwords) - 1) as u8);
                    let wide_addr = if is_before(min_cand.addr, b, first_pos) {
                        min_cand.addr
                    } else if let Some(base) = min_cand.base {
                        if min_cand.off == 0 {
                            base
                        } else {
                            let off_c = self.i32(min_cand.off);
                            let add_id = self.insts.len() as u32;
                            self.insts.push(Inst {
                                ty: i32_ty,
                                op: Op::Bin(Bin::Add, base, off_c),
                            });
                            insertions.push((first_pos, add_id));
                            V::Inst(add_id)
                        }
                    } else {
                        continue;
                    };

                    if let Op::Call(_, ref mut args) = self.insts[min_cand.inst as usize].op {
                        args[2] = wide_addr;
                        args[4] = wide_mask;
                    }
                    if min_cand.pos != first_pos {
                        removed[min_cand.pos] = true;
                        insertions.push((first_pos, min_cand.inst));
                    }
                    let wide_v = V::Inst(min_cand.inst);
                    for c in &run {
                        let lane_base = (c.off - run_start) / 4;
                        if c.inst != min_cand.inst {
                            removed[c.pos] = true;
                        }
                        for k in 0..c.width {
                            let dst_lane = lane_base + k;
                            if !(c.inst == min_cand.inst && dst_lane == k) {
                                repl_extract.insert((c.inst, k), (wide_v, dst_lane));
                            }
                        }
                    }
                    any_changed = true;
                }
            }
            if !removed.iter().any(|&r| r) && insertions.is_empty() {
                continue;
            }
            insertions.sort_by_key(|&(pos, _)| pos);
            let old_body = std::mem::take(&mut self.blocks[b].body);
            let mut new_body = Vec::with_capacity(old_body.len() + insertions.len());
            let mut ins_it = insertions.into_iter().peekable();
            for (pos, id) in old_body.into_iter().enumerate() {
                while let Some(&(ins_pos, ins_id)) = ins_it.peek()
                    && ins_pos == pos
                {
                    new_body.push(ins_id);
                    ins_it.next();
                }
                if !removed[pos] {
                    new_body.push(id);
                }
            }
            for (_, ins_id) in ins_it {
                new_body.push(ins_id);
            }
            self.blocks[b].body = new_body;
        }
        if !repl_extract.is_empty() {
            for inst in &mut self.insts {
                if let Op::Extract(V::Inst(src), k) = inst.op
                    && let Some(&(new_v, new_k)) = repl_extract.get(&(src, k))
                {
                    inst.op = Op::Extract(new_v, new_k);
                }
            }
        }
        any_changed
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadPlan {
    Clamp(usize),
    Rows,
    Wide,
}

#[rustfmt::skip]
fn plan(hash: u64) -> Option<ReadPlan> {
    use ReadPlan::*;
    match hash {
        0x2bf9_1065_944b_cff4 => Some(Clamp(16)),
        0x005f_e88e_c1bd_c0c7 | 0x007a_0cde_3118_f827 | 0x00d0_0b00_4a89_4cbc
        | 0x012a_82c0_89af_d62f | 0x014c_fc97_49d0_58e9 | 0x043d_bac8_8f8a_b0a8
        | 0x04b9_be37_56e8_f41c | 0x04c0_b379_3d25_5541 | 0x0536_180f_64d9_b0c8
        | 0x05cd_62db_489a_f324 | 0x06d8_cea6_aafd_5613 | 0x072f_26da_e882_4688
        | 0x072f_5fe9_6efd_27e1 | 0x0750_cb2d_975c_7563 | 0x090e_fc0c_ef5e_b988
        | 0x093c_6454_6c55_554e | 0x0979_c518_9155_cf3f | 0x0ac6_7171_6428_1c2d
        | 0x0ae2_3eda_8ad2_7070 | 0x0ae6_9044_bfd1_5035 | 0x0c05_bf3e_ff97_d130
        | 0x0c6c_5a3a_58e6_616b | 0x0ce8_8770_4e52_e51d | 0x0d15_75a3_96df_e513
        | 0x0d1c_025b_120f_0769 | 0x0d28_ae16_0c9e_5a6b | 0x0f46_93d5_6bb6_3abc
        | 0x0f73_a9ae_763e_96e2 | 0x0fbc_5c91_bdab_02d2 | 0x109a_05f5_3196_cbeb
        | 0x10fb_ce8b_21e7_a83b | 0x123d_7d62_7261_46e3 | 0x12b5_b5f4_f31e_dfe6
        | 0x139e_bdf0_8050_bc7c | 0x1455_128c_18e8_3c3c | 0x1544_c612_dfdb_3da6
        | 0x166f_b96b_4a45_84e0 | 0x175b_7bea_0cfc_9a9c | 0x176c_8721_ccfd_e627
        | 0x17af_15c4_015c_b4b6 | 0x1866_7fd5_9883_2386 | 0x18bb_b989_c875_c8fb
        | 0x1921_f28e_f78e_3a4b | 0x19ac_d330_dacc_8f32 | 0x1b33_8d68_503d_71f4
        | 0x1b76_b94a_7050_f184 | 0x1c02_f813_1c50_8c75 | 0x1cc6_73b9_ca0a_7f9b
        | 0x21bd_0083_6e1d_fae5 | 0x231d_2daa_6678_9312 | 0x235e_5686_9c1e_a883
        | 0x2445_3153_db03_0f99 | 0x2486_510c_8afe_ef34 | 0x24c5_e0da_d905_1853
        | 0x251d_57fa_0adf_0b53 | 0x2630_8057_e187_c810 | 0x2631_9e68_357c_ef57
        | 0x26f6_e6d8_6788_f3f1 | 0x27af_b654_6fe3_e225 | 0x2809_67ad_158c_ee0b
        | 0x29f7_805f_fefc_2e63 | 0x2a3b_a3bf_6e85_bf3e | 0x2ace_cda8_040b_3e85
        | 0x2b6c_0038_3564_a6e5 | 0x2c2c_efe0_6f04_8390 | 0x2c3c_2602_cf51_d780
        | 0x2cdb_0c5a_958f_7384 | 0x2dee_c721_a63f_e8a5 | 0x2eae_3bf9_26b7_9044
        | 0x2f1e_044d_7a49_d13f | 0x3161_3f72_8a8d_1b31 | 0x319e_a2cf_d3d2_94a6
        | 0x31c6_eff3_a81e_08d9 | 0x3225_bca2_7ebe_64b1 | 0x345d_cf88_8279_7846
        | 0x3509_9bfb_a71e_7c3b | 0x351e_6df7_2de6_b425 | 0x3595_cb5d_0495_7f19
        | 0x35b8_05a0_42cf_5b81 | 0x363c_4792_eb06_1230 | 0x374c_ff5e_94fe_e812
        | 0x37f3_63f0_a5dc_d806 | 0x3839_9c46_0697_b9ae | 0x3847_458f_4ceb_b0ba
        | 0x38bf_0814_e721_a1b3 | 0x38d7_a05a_71b6_88dd | 0x3983_3fb2_7f99_ac9e
        | 0x3993_6c25_c221_af47 | 0x3a65_9496_1b92_47e7 | 0x3b40_8d7e_675f_ddc5
        | 0x3b8e_20bf_bc47_af72 | 0x3ca0_4b54_7dcb_4960 | 0x3e7c_f029_8495_d048
        | 0x3eae_5710_8a7d_5624 | 0x3ec6_2eca_bb36_f1d2 | 0x418f_3fdf_020b_9eda
        | 0x41b1_fbed_3ee9_b8ff | 0x41f0_4527_507d_7f25 | 0x4332_a100_adad_3d40
        | 0x433c_c979_eb56_6e2f | 0x43c9_2378_a1d4_222d | 0x43cf_b5b6_9105_e332
        | 0x4437_21b0_c439_5ab2 | 0x4452_09c4_ba12_b9b4 | 0x4479_187a_f47f_2660
        | 0x44ae_ccea_80e1_b363 | 0x45c9_2276_3602_b723 | 0x4639_5a33_fdf2_a3fa
        | 0x4729_0dd6_5198_197a | 0x4919_1d94_c426_9c01 | 0x4a55_d212_cc63_c4ad
        | 0x4c1c_0bc0_1e07_c903 | 0x4ddf_5f91_3a33_104a | 0x4df7_24be_79ba_02eb
        | 0x4e12_d1e7_c112_dfc2 | 0x4e35_b816_f2f9_1d68 | 0x4e69_dc87_70bf_27fc
        | 0x4ee6_e34d_8e00_8c63 | 0x4ef3_5022_ff26_c5bb | 0x4fb6_58bc_7969_85d3
        | 0x503c_f21e_e399_2b39 | 0x52ab_310c_43b9_f99c | 0x52e5_eb0a_1537_8a84
        | 0x53a2_a19c_f91c_6088 | 0x5408_a8dd_45df_9e6f | 0x5515_7e53_6826_fe12
        | 0x5575_43dc_931f_71ba | 0x5588_031a_7d0d_ce3d | 0x5611_868d_9668_1884
        | 0x5661_fc67_ffee_fd94 | 0x56ec_c843_f77e_b4f6 | 0x573d_1857_e903_fab5
        | 0x5862_5983_09ec_ead4 | 0x5987_4b28_fd64_363d | 0x5a80_1f1f_568c_7abd
        | 0x5bd9_5fde_c765_c0d6 | 0x5cbc_ffe7_dfa1_8da4 | 0x5db1_99c4_1c57_4f29
        | 0x5ee1_6a18_f3bd_e6b6 | 0x60f9_7463_72f4_ad2d | 0x6122_1a3a_e184_6396
        | 0x6231_d4a8_e88f_458c | 0x62f7_61fb_777f_c811 | 0x635c_530c_bf12_13c5
        | 0x6431_0162_4bd1_4159 | 0x64e3_fe85_56c8_8111 | 0x6551_1934_598e_485c
        | 0x65f7_7591_e75b_781c | 0x65ff_39a8_ba36_44f8 | 0x6619_7aea_7ca5_2bed
        | 0x68c8_4b42_e8c2_0daf | 0x68fe_f57d_3d30_ad57 | 0x6937_838f_6f0a_9992
        | 0x69f8_0c99_0358_862a | 0x6a19_b6c5_2002_3886 | 0x6a20_509b_65f9_a5f1
        | 0x6a84_008f_d80c_7e59 | 0x6aea_ab05_5afc_4bff | 0x6b57_e37f_e499_c6e7
        | 0x6baf_9e1f_9b16_8934 | 0x6cac_da74_294c_643f | 0x6d66_d5fc_e7b0_3ecc
        | 0x6e75_0a37_b1da_6949 | 0x70c4_f594_93d7_8540 | 0x713a_8abb_fa34_41e2
        | 0x7333_603e_0e1b_4e90 | 0x7364_4c6a_0b7b_5b35 | 0x736b_337d_48bc_0c57
        | 0x7379_e0b1_5d7c_2ec9 | 0x74d0_1663_4e50_b80e | 0x7701_08a1_0a7d_f56c
        | 0x77dc_d54f_0a46_e795 | 0x7855_4d2d_f24d_ebb4 | 0x7933_d968_ca09_5766
        | 0x7941_98ca_2f7c_9b67 | 0x7a3a_98e6_edbc_f11f | 0x7b48_1d95_57d3_5920
        | 0x7d35_a980_7969_6eee | 0x7e20_7eb5_be12_cde0 | 0x7e34_468f_0fdf_57bf
        | 0x80e6_426b_cce9_ceb7 | 0x8174_9e9d_e9a4_8b7b | 0x818a_9a0e_c6a5_3abb
        | 0x81de_d3fe_9323_3db5 | 0x8228_bad3_c320_157c | 0x8258_5ef9_bcdc_4f9f
        | 0x82b7_719a_9232_280b | 0x8528_18c4_4e20_dc70 | 0x857b_2e13_c9cc_107f
        | 0x85c4_2c66_4890_10c0 | 0x85ea_ffa5_9a3a_6ecf | 0x8678_d3f4_3fd2_b498
        | 0x867e_5203_05f7_03b2 | 0x86b7_d191_2899_c047 | 0x8764_9fe3_f22a_8ade
        | 0x8866_d7d1_9733_564c | 0x8977_1a8c_9b01_b095 | 0x899b_c578_934b_c5be
        | 0x89af_edb5_b772_0e76 | 0x89d0_8e56_1897_d4e5 | 0x89e9_ab13_95b5_d1c9
        | 0x8a13_d3da_7f64_b8d1 | 0x8a62_1a22_0947_67f3 | 0x8b96_c511_f839_323e
        | 0x8c8f_0165_ddd5_199d | 0x8e9b_3db8_a3ee_ba51 | 0x8fc7_2d8f_a74c_12f0
        | 0x9135_12a6_1052_ce7e | 0x916a_df6c_9ee1_bd5f | 0x9214_ed39_1b7f_8483
        | 0x9366_7197_d3d0_5e1c | 0x93b7_1eca_ee34_1239 | 0x9452_ffb5_434e_4e15
        | 0x945e_be8a_c96f_3b06 | 0x94d2_8115_1ca5_8b4f | 0x94e5_56bd_891d_dd88
        | 0x953b_edd8_dae9_8a6a | 0x9616_b2b4_3090_f859 | 0x963e_8907_0f3c_fff7
        | 0x9735_6b4f_cf9f_bb3f | 0x97cd_f70a_c9cf_5525 | 0x98f8_0c44_e029_ee25
        | 0x994f_3767_080d_25e7 | 0x99bd_cd7c_5640_452d | 0x99c7_7b68_6a2d_332c
        | 0x9aff_566c_a0fa_7c98 | 0x9b33_0a4c_15bc_3e97 | 0x9b89_a04a_a543_7ac8
        | 0x9bbe_c8ce_692d_7468 | 0x9bd8_ee86_7331_df96 | 0x9bfc_2a16_c35c_b95b
        | 0x9c27_a1ca_4169_4809 | 0x9c6c_7fb3_45f3_9611 | 0x9cff_a7bb_2f76_74a4
        | 0x9d33_c85e_9bea_59ff | 0x9d63_a413_75b8_2d3e | 0x9dba_6712_6e05_1d99
        | 0xa0ce_4bef_0ae9_7c3f | 0xa0f0_a3c9_7bd2_074d | 0xa108_118d_1cfe_4b92
        | 0xa223_e485_dd82_47a3 | 0xa232_d586_98d8_eb52 | 0xa23a_cd1b_8bc1_8558
        | 0xa264_22c0_1dcf_5612 | 0xa2d8_80ad_5dea_1f45 | 0xa466_a770_c5ef_17c2
        | 0xa4fc_ba22_59cd_aae0 | 0xa5a7_9f92_5460_d149 | 0xa5d8_f398_92a6_3276
        | 0xa62a_bba7_a1c3_5478 | 0xa67d_0bcd_e30c_ead3 | 0xa686_a374_bbf8_63c1
        | 0xa6a6_702e_5c2a_8ba9 | 0xa732_84b6_0aa3_03ed | 0xa77d_5425_456e_b591
        | 0xa781_0462_95be_83b0 | 0xa7a2_0f06_a332_60f9 | 0xa83d_c955_b7fb_a106
        | 0xa97a_5ee6_3467_4a04 | 0xaa01_7fca_6b1f_eb21 | 0xaab1_b3c7_248e_e5de
        | 0xab56_a3ca_a428_829c | 0xab86_c58d_fc01_72fa | 0xada8_ac71_a435_8fc2
        | 0xadad_836e_0cab_90b1 | 0xaddd_6405_1900_9bb3 | 0xaf69_9733_316b_4979
        | 0xaf6d_42b8_0481_c3a5 | 0xb084_b0f9_4910_ed53 | 0xb15b_a489_6d65_0511
        | 0xb188_c597_5f64_f080 | 0xb352_dd91_1b66_5364 | 0xb36c_288f_ccc7_67b0
        | 0xb3ba_0ef9_ee35_2720 | 0xb423_982f_4628_4148 | 0xb5b1_26d0_2d32_5d8e
        | 0xb723_18ff_95f3_61f0 | 0xb743_ab65_5d33_78be | 0xb7a8_1f5b_96f4_ca93
        | 0xb960_b305_bfb0_4b24 | 0xb965_de04_5492_7785 | 0xba6b_121c_0df1_1539
        | 0xba8d_52f4_ea1a_1bac | 0xbabb_8f7e_f413_ec3b | 0xbaf2_e2e8_03a5_8d6a
        | 0xbb8e_58b3_ddd9_3bfd | 0xbf50_707c_694a_526d | 0xc04f_2607_c700_bdb9
        | 0xc07f_3f55_1c2e_4dbc | 0xc0b5_6ee9_03fc_6dfb | 0xc0f0_db84_d228_f441
        | 0xc100_f3c6_9964_8196 | 0xc10e_7d95_d826_6d2a | 0xc18c_d310_64bf_3032
        | 0xc1e8_98e2_ca39_af60 | 0xc26d_76ef_429e_ca2c | 0xc2b6_094a_1b33_5d3f
        | 0xc2b9_63cd_8c15_4f0a | 0xc308_31f1_7a5e_4f49 | 0xc37b_4717_9d5d_862a
        | 0xc3f6_5a5e_b6b8_cbb3 | 0xc421_da89_dcdc_9cf2 | 0xc47e_03e0_e394_6741
        | 0xc516_14f3_ef3d_aea4 | 0xc53d_ca87_cf20_8240 | 0xc568_7f9e_c968_48e8
        | 0xc5ff_a556_ab92_6155 | 0xc7d6_de70_cb73_254d | 0xc82b_7a0b_51f8_f8a9
        | 0xc881_e543_ae1c_b529 | 0xc8c5_3d32_de5c_858d | 0xc962_201c_ddbd_d7dd
        | 0xc98d_45f9_c075_7861 | 0xca34_c264_c930_ef2f | 0xcb14_f065_db60_79f4
        | 0xcbb0_b60f_b1cb_40a9 | 0xcf43_bdbf_c75c_9296 | 0xcf92_64a0_21fd_83a4
        | 0xd0b7_bf52_1247_e3b3 | 0xd2bb_e106_855b_ffb0 | 0xd3bf_7d8d_c468_a3d7
        | 0xd46a_6877_9249_8e95 | 0xd62b_c405_f614_313a | 0xd6c4_91e1_d17d_60cb
        | 0xd70a_bcab_d018_addd | 0xd70b_55fe_187a_d6c1 | 0xd7db_5773_1ada_919b
        | 0xd84e_50da_d3dc_0a3e | 0xd9b6_b034_9db3_f236 | 0xd9d9_ace5_f3e3_024d
        | 0xd9df_25d9_d5b0_4921 | 0xdb07_933e_964e_e6d6 | 0xdb48_35a3_6444_9a45
        | 0xdbbc_6ccc_5696_3935 | 0xdcae_ffba_207f_ac33 | 0xdeec_5fb8_6d9c_c5f3
        | 0xdf4b_2c77_98c1_4c90 | 0xe135_eaf3_9576_263a | 0xe388_6531_5b05_0ed9
        | 0xe457_c8c4_3a57_1b0d | 0xe4cb_62d9_6e50_bf06 | 0xe59d_263e_a2af_2987
        | 0xe5e9_af2b_bd2c_006a | 0xe70d_cdec_3cdc_b398 | 0xe784_20aa_9667_7632
        | 0xe7bd_d8b0_8128_6a92 | 0xe819_d0b3_1c21_3166 | 0xe831_c973_bd33_5f0d
        | 0xe846_8d7d_f5c4_e670 | 0xe920_d925_82cb_15f1 | 0xea11_00d0_f856_4245
        | 0xea3c_4866_d511_f59b | 0xea44_aeaf_a5b7_e1aa | 0xea86_89d4_263d_085e
        | 0xeb07_3fab_cb49_e7b3 | 0xec6e_4c36_3cf9_ef2b | 0xecfe_2f83_17bd_a619
        | 0xee8a_4445_86df_e30d | 0xeeb2_558f_ec85_0813 | 0xeeb9_7066_e5b7_6ccd
        | 0xef11_1e39_488b_7561 | 0xef54_0905_3e14_aa82 | 0xef8d_349e_75ba_18d5
        | 0xefc0_89fe_381c_43bf | 0xf018_c205_b519_9d39 | 0xf186_652c_a89d_233f
        | 0xf23a_c518_7c49_056a | 0xf34f_6567_3310_ac88 | 0xf360_a726_9852_333d
        | 0xf3c7_5a86_47f7_60c7 | 0xf580_4c93_b00e_a73e | 0xf5ae_08ee_9859_334e
        | 0xf5e4_7a11_3186_781b | 0xf607_be37_ee4f_ba77 | 0xf708_04d0_1fad_61ad
        | 0xf841_ad74_ec6e_7367 | 0xf8d2_d6af_f090_9e7e | 0xf99d_de99_a70a_0c43
        | 0xf9c7_9a2d_484b_d75a | 0xfa45_5c8a_3c32_577b | 0xfb4e_ce57_6123_f573
        | 0xfc1c_ab9b_70dd_327a | 0xfc2e_14d6_9717_85dd | 0xfcee_6129_43c0_08e0
        | 0xfd08_d25a_8c75_5b78 | 0xfd3e_0589_0994_5af2 | 0xfd67_a8f1_ed9d_bd52
        | 0xfdd5_6d97_a806_bcca | 0xfe25_cd46_21ff_8bd8 | 0xfee7_90e8_6903_ba4b
        | 0xfef3_40f6_a22a_d59d => Some(Clamp(2)),
        0x7f6c_3d8d_319e_6d29 | 0xb836_83e4_8aba_b9bd | 0xe09b_484b_7400_df95 => Some(Rows),
        0x0679_6b9a_23b4_a7b1 | 0x0d6e_8ac9_3cce_a91b | 0x20ab_5ea4_4cad_8dca
        | 0x2d1a_812e_23c2_b70f | 0x2dc1_a067_9103_6e46 | 0x36f0_4a4e_d0ad_1d9b
        | 0x3d12_1c93_c7f9_a057 | 0x4c97_c2ac_777e_bc3c | 0x4c9c_d93d_98b9_347f
        | 0x4fed_4bf6_248d_bea2 | 0x5429_17a7_b1af_4dcd | 0x5b91_9f37_8a79_b1a1
        | 0x5e19_7ce9_5da2_d6ad | 0x7398_df71_d31f_c190 | 0x782e_8e19_cfa2_1ce1
        | 0x8d08_99ce_5fcf_72a7 | 0x9523_3550_c259_a69e | 0x962a_7cfc_5520_cf4f
        | 0x9c15_f00b_c280_65f6 | 0xa998_3f75_e1e9_74a1 | 0xc5c4_a7e3_1b5a_a399
        | 0xd193_4235_b4c1_a802 | 0xdafa_edf3_b3cf_3c09 | 0xe510_f34f_4e2a_badb
        | 0xfb25_1bdc_3c45_0bd3 => Some(Wide),
        _ => None,
    }
}

impl Module {
    pub(super) fn optimize_read_paths(&mut self) -> bool {
        use crate::emit;
        let Some(p) = plan(emit::by_hash::current_hash()) else {
            return false;
        };
        if !emit::host_nvidia()
            || emit::host_max_wave() != 32
            || !emit::host_blackwell()
        {
            return false;
        }
        match p {
            ReadPlan::Clamp(n) => self.share_clamp_room(n),
            ReadPlan::Rows => self.merge_read_rows(),
            ReadPlan::Wide => {
                if !self.coalesce_late_raw_loads() {
                    return false;
                }
                self.drop_dead();
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(m: &mut Module, b: usize) -> V {
        let ty = m.int(32);
        let z = m.i32(0);
        m.emit_dx_op(b, "threadId.i32", Attr::ReadNone, ty, 93, &[z])
    }

    fn clamp(m: &mut Module, b: usize, x: V, limit: V) -> V {
        let ty = m.int(32);
        m.emit_dx_op(b, "binary.i32", Attr::ReadNone, ty, 40, &[x, limit])
    }

    #[test]
    fn shifted_clamp_keeps_guest_wrap_and_proves_shift() {
        let mut m = Module::default();
        let b = m.new_block();
        let x = input(&mut m, b);
        let r = m.i32(REACH as u32);
        let mask = m.i32(12);
        let shift = m.bin(b, Bin::And, x, mask);
        let one = m.i32(1);
        let addr = m.bin(b, Bin::Add, x, one);
        let a = clamp(&mut m, b, addr, r);
        let overflow = m.i32(REACH as u32 + 1);
        let arr = m.array(2, m.type_of(x));
        let lds = m.global("out", arr, 3);
        for (i, (s, limit, ok)) in [
            (shift, r, true),
            (x, r, false),
            (overflow, r, false),
            (shift, overflow, false),
            (shift, r, true),
        ]
        .into_iter()
        .enumerate()
        {
            let sum = m.bin(b, Bin::Add, s, a);
            let y = clamp(&mut m, b, sum, limit);
            let V::Inst(id) = y else { unreachable!() };
            assert_eq!(m.shifted_clamp(id), ok.then_some((addr, s)));
            if ok {
                let idx = m.i32(u32::from(i > 0));
                let p = m.element(b, lds, idx);
                m.store(b, p, y);
            }
        }
        m.terminate(b, Term::Ret);
        assert!(!m.share_clamp_room(3));
        assert!(m.share_clamp_room(2));
        assert_eq!(
            m.blocks[b]
                .body
                .iter()
                .filter(|&&id| matches!(m.insts[id as usize].op, Op::Bin(Bin::Sub, a, s) if a == r && s == shift))
                .count(),
            1
        );
    }
}
