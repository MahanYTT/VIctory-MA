//! BDD-based acyclic lane-demand analysis for eliding redundant `Select`s.
//!
//! When control-flow structurisation leaves an EXEC guard on a vector write
//! (`Select(guard, new_val, old_val)`) or a shader uses `v_cndmask_b32`
//! (`Select(mask, true_val, false_val)`), downstream consumers often observe
//! that register only on lanes where the guard/mask is already implied true
//! (or implied false) by enclosing branches or outer guards.
//!
//! This pass partitions each program's reverse-postorder CFG into bounded
//! acyclic regions (breaking at every loop header / back-edge, at 64 blocks,
//! or at 144 tracked predicates) and builds a compact, node-budgeted ROBDD per
//! region over [`Atom`]s imported from [`Structured::bools`]:
//!
//! - Forward over the region, it computes each block's reachability predicate
//!   `paths[b]` along non-wide conditional branch edges.
//! - Backward over the region, it propagates the exact lane-demand predicate
//!   `needs[v]` for every SSA value defined in the region through pure per-lane
//!   instructions and acyclic `Phi` edges.
//! - At each EXEC-guarded VGPR write (`Select(g, new, old)`) and tracked
//!   `v_cndmask_b32` (`Select(m, src1, src0)`):
//!   - If `active ∧ ¬cond == FALSE`, the false arm is never observed and the
//!     select collapses unconditionally to the true arm (`TakeNew` / `TakeTrue`).
//!   - If `active ∧ cond == FALSE`, the true arm is never observed and the
//!     select collapses unconditionally to the false arm (`TakeOld` / `TakeFalse`).
//!
//! Safety invariants (fail closed to `Keep`):
//! - Loop headers and cyclic back-edges start fresh regions and mark cross-region
//!   and looped-phi uses as universally demanded (`TRUE`).
//! - Any BDD node-budget or variable-budget overflow falls back to `TRUE`.
//! - Cross-lane, quad, derivative, DPP, SDWA, wave, barrier, atomic, export,
//!   and synthetic ray-query instructions demand all operands with `TRUE` and
//!   never collapse.
//! - Stripped forms with left-out branches (`!st.left.is_empty()`) skip the
//!   pass completely so per-lane `stays` guards are untouched.
//!
//! Controlled by `VICTORY_LANE_DEMAND` (default ON unless `0`, `off`, or `false`).

use std::collections::HashMap;

use crate::gfx10::{Fields, NULL, Operand};
use crate::ir::{Inst, Program, Reg, Value};
use crate::structure::{Atom, Bool, Bools, LaneExit, Structured};

/// `VICTORY_LANE_DEMAND` (default on; `0`, `off`, or `false` disables).
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| super::lower::env_switch_on("VICTORY_LANE_DEMAND"))
}

/// How an EXEC-guarded VGPR write `Select(guard, new, old)` simplifies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuardCollapse {
    Keep,
    TakeNew,
    TakeOld,
}

/// How a tracked `v_cndmask_b32` (`Select(mask, src1, src0)`) simplifies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CndmaskCollapse {
    Keep,
    TakeTrue,
    TakeFalse,
}

/// Per-value and per-site `Select` collapse decisions for one lowering.
#[derive(Default, Debug, Clone)]
pub(crate) struct LaneValues {
    guards: HashMap<Value, GuardCollapse>,
    cndmasks: HashMap<(usize, usize), CndmaskCollapse>,
}

impl LaneValues {
    #[inline]
    pub(crate) fn guard_collapse(&self, value: Value) -> GuardCollapse {
        self.guards
            .get(&value)
            .copied()
            .unwrap_or(GuardCollapse::Keep)
    }

    #[inline]
    pub(crate) fn cndmask_collapse(&self, block: usize, inst: usize) -> CndmaskCollapse {
        self.cndmasks
            .get(&(block, inst))
            .copied()
            .unwrap_or(CndmaskCollapse::Keep)
    }
}

type Bit = u32;
const FALSE: Bit = 0;
const TRUE: Bit = 1;
const TERMINAL: u32 = u32::MAX;
const MAX_NODES: usize = 16_384;
const MAX_VARS: u32 = 192;
const MAX_MEMO: usize = 65_536;

#[derive(Default)]
struct FxHasher(u64);

impl std::hash::Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(i)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

type FxMap<K, V> = HashMap<K, V, std::hash::BuildHasherDefault<FxHasher>>;

/// Compact, strictly budgeted local ROBDD over [`Atom`]s.
struct Bdd {
    nodes: Vec<(u32, Bit, Bit)>,
    unique: FxMap<(u32, Bit, Bit), Bit>,
    memo: FxMap<(Bit, Bit, Bit), Bit>,
    atoms: FxMap<Atom, u32>,
    imported: FxMap<Bool, Bit>,
    node_limit: usize,
}

impl Bdd {
    fn with_limit(node_limit: usize) -> Self {
        Self {
            nodes: vec![(TERMINAL, FALSE, FALSE), (TERMINAL, TRUE, TRUE)],
            unique: FxMap::default(),
            memo: FxMap::default(),
            atoms: FxMap::default(),
            imported: FxMap::default(),
            node_limit,
        }
    }

    fn reset(&mut self) {
        self.nodes.truncate(2);
        self.unique.clear();
        self.memo.clear();
        self.atoms.clear();
        self.imported.clear();
    }

    fn atom(&mut self, atom: Atom) -> Option<Bit> {
        let var = if let Some(&v) = self.atoms.get(&atom) {
            v
        } else {
            let next = self.atoms.len() as u32;
            if next >= MAX_VARS {
                return None;
            }
            self.atoms.insert(atom, next);
            next
        };
        self.mk(var, FALSE, TRUE)
    }

    fn mk(&mut self, var: u32, lo: Bit, hi: Bit) -> Option<Bit> {
        if lo == hi {
            return Some(lo);
        }
        let key = (var, lo, hi);
        if let Some(&id) = self.unique.get(&key) {
            return Some(id);
        }
        if self.nodes.len() >= self.node_limit {
            return None;
        }
        let id = self.nodes.len() as Bit;
        self.nodes.push(key);
        self.unique.insert(key, id);
        Some(id)
    }

    #[inline]
    fn split(&self, b: Bit, var: u32) -> (Bit, Bit) {
        let (bv, lo, hi) = self.nodes[b as usize];
        if bv == var { (lo, hi) } else { (b, b) }
    }

    fn ite(&mut self, f: Bit, g: Bit, h: Bit) -> Option<Bit> {
        if f == TRUE {
            return Some(g);
        }
        if f == FALSE {
            return Some(h);
        }
        let g = if g == f { TRUE } else { g };
        let h = if h == f { FALSE } else { h };
        if g == h {
            return Some(g);
        }
        if (g, h) == (TRUE, FALSE) {
            return Some(f);
        }
        let key = (f, g, h);
        if let Some(&r) = self.memo.get(&key) {
            return Some(r);
        }
        let var = self.nodes[f as usize]
            .0
            .min(self.nodes[g as usize].0)
            .min(self.nodes[h as usize].0);
        let (f0, f1) = self.split(f, var);
        let (g0, g1) = self.split(g, var);
        let (h0, h1) = self.split(h, var);
        let lo = self.ite(f0, g0, h0)?;
        let hi = self.ite(f1, g1, h1)?;
        let r = self.mk(var, lo, hi)?;
        if self.memo.len() < MAX_MEMO {
            self.memo.insert(key, r);
        }
        Some(r)
    }

    #[inline]
    fn and(&mut self, a: Bit, b: Bit) -> Option<Bit> {
        let (a, b) = if a <= b { (a, b) } else { (b, a) };
        self.ite(a, b, FALSE)
    }

    #[inline]
    fn or(&mut self, a: Bit, b: Bit) -> Option<Bit> {
        let (a, b) = if a <= b { (a, b) } else { (b, a) };
        self.ite(a, TRUE, b)
    }

    #[inline]
    fn not(&mut self, a: Bit) -> Option<Bit> {
        self.ite(a, FALSE, TRUE)
    }

    fn import(&mut self, bools: &Bools, b: Bool) -> Option<Bit> {
        if b == Bool::FALSE {
            return Some(FALSE);
        }
        if b == Bool::TRUE {
            return Some(TRUE);
        }
        if let Some(&r) = self.imported.get(&b) {
            return Some(r);
        }
        let (atom, lo, hi) = bools.node(b)?;
        let v = self.atom(atom)?;
        let lo = self.import(bools, lo)?;
        let hi = self.import(bools, hi)?;
        let r = self.ite(v, hi, lo)?;
        self.imported.insert(b, r);
        Some(r)
    }
}

fn edge_cond(bdd: &mut Bdd, st: &Structured, pred: usize, target: usize, path: Bit) -> Bit {
    if st.wide.contains(&pred) {
        return path;
    }
    let LaneExit::Branch {
        when,
        taken,
        not_taken,
    } = st.exits[pred]
    else {
        return path;
    };
    if taken == not_taken || (taken != target && not_taken != target) {
        return path;
    }
    let Some(w) = bdd.import(&st.bools, when) else {
        return path;
    };
    let cond = if target == taken {
        w
    } else {
        match bdd.not(w) {
            Some(nw) => nw,
            None => return path,
        }
    };
    bdd.and(path, cond).unwrap_or(path)
}

/// Instructions whose operands may be observed by other lanes in the wave or quad,
/// or that cannot have demand narrowed per lane.
fn is_cross_lane_or_barrier(inst: &Inst) -> bool {
    let name = inst.name();
    if name == "s_barrier"
        || name.starts_with("s_sendmsg")
        || name.starts_with("ds_")
        || name.starts_with("v_permlane")
        || name.starts_with("v_movrel")
        || name.starts_with("v_swaprel")
        || name.starts_with("v_mbcnt")
        || name.starts_with("v_interp")
        || matches!(
            name,
            "v_readfirstlane_b32" | "v_readlane_b32" | "v_writelane_b32" | "v_swap_b32"
        )
    {
        return true;
    }
    match &inst.fields {
        Fields::Valu(v) => v.dpp.is_some(),
        Fields::Vintrp { .. } | Fields::Ds { .. } => true,
        Fields::Image { .. } => {
            // Implicit-LOD samples read quad-neighbour coordinates for derivatives;
            // BVH node tests are complex multi-channel ops.
            name.starts_with("image_bvh")
                || (name.starts_with("image_sample")
                    && !(name.contains("_lz") || name.contains("_l_") || name.ends_with("_l")))
        }
        _ => false,
    }
}

/// Pure per-lane memory stores whose guard cleanly skips inactive lanes.
fn is_pure_per_lane_store(inst: &Inst) -> bool {
    let name = inst.name();
    match &inst.fields {
        Fields::Buffer { lds: false, tfe: false, .. } => name.contains("_store_"),
        Fields::Flat { lds: false, .. } => name.starts_with("global_store_"),
        Fields::Image { tfe: false, lwe: false, .. } => name.starts_with("image_store"),
        _ => false,
    }
}

/// Pure per-lane instructions that write VGPRs without side effects or cross-lane reads.
fn is_pure_per_lane_vgpr_def(inst: &Inst) -> bool {
    let name = inst.name();
    match &inst.fields {
        Fields::Valu(v) => {
            v.dpp.is_none()
                && !name.starts_with("v_cmp_")
                && !name.starts_with("v_cmpx_")
                && matches!(v.dst, Some(Operand::Vector { .. }))
        }
        Fields::Buffer { lds: false, tfe: false, .. } => name.contains("_load_"),
        // `global_load_*` calls `Lower::memory`, which stores page-fault metadata
        // into `SLOT_FAULTS` on active lanes; keep its address operands demanded on
        // every active lane of `guard` instead of treating it as pure.
        Fields::Image { tfe: false, lwe: false, .. } => {
            name.starts_with("image_load")
                || name.starts_with("image_sample_lz")
                || name.starts_with("image_sample_c_lz")
                || name.starts_with("image_sample_l")
                || name.starts_with("image_sample_c_l")
        }
        _ => false,
    }
}

/// True when a VALU instruction only partially overwrites its destination VGPR
/// (SDWA byte/word write or 16-bit half-preserving op), so the EXEC-guard select
/// must not be elided independently of the preserved bits.
fn is_partial_or_special_write(inst: &Inst) -> bool {
    let name = inst.name();
    let Fields::Valu(v) = &inst.fields else {
        return false;
    };
    if v.sdwa.is_some()
        || matches!(name, "v_fma_mixlo_f16" | "v_fma_mixhi_f16")
        || (v.opsel & 8 != 0 && !name.starts_with("v_pk_") && !name.starts_with("v_dot"))
    {
        return true;
    }
    let partial_16 = name.ends_with("_f16")
        || name.ends_with("_u16")
        || name.ends_with("_i16")
        || name.ends_with("_b16")
        || name.contains("_f16_")
        || name.contains("_u16_")
        || name.contains("_i16_")
        || name.contains("_b16_");
    let full_32 = name.starts_with("v_pk_")
        || name.starts_with("v_cvt_pk")
        || name.starts_with("v_cvt_f32_")
        || name.starts_with("v_cvt_u32_")
        || name.starts_with("v_cvt_i32_")
        || name.starts_with("v_pack_b32_")
        || name.starts_with("v_dot");
    partial_16 && !full_32
}

/// True when a VALU instruction also consumes its destination VGPR's old value
/// as an arithmetic accumulator (RMW).
fn reads_dst_as_input(inst: &Inst) -> bool {
    let name = inst.name();
    is_partial_or_special_write(inst)
        || name.starts_with("v_fmac_")
        || name.starts_with("v_mac_")
        || name.contains("dot2c")
        || name.contains("dot4c")
        || name.contains("dot8c")
}

#[derive(Clone, Copy)]
struct Range {
    first: usize,
    end: usize,
    has_select: bool,
}

fn operand_value(inst: &Inst, op: &Operand) -> Option<Value> {
    match *op {
        Operand::Vector { reg, .. } => inst.read(Reg::V(reg)),
        Operand::Scalar { code, .. } if code != NULL => inst.read(Reg::S(code)),
        _ => None,
    }
}

/// Runs BDD-based acyclic lane-demand analysis over `p` and `st`.
pub(crate) fn analyze(p: &Program, st: &Structured) -> LaneValues {
    analyze_with_limit(p, st, MAX_NODES)
}

fn analyze_with_limit(p: &Program, st: &Structured, node_limit: usize) -> LaneValues {
    if p.blocks.is_empty() || !st.left.is_empty() {
        return LaneValues::default();
    }

    let n = p.blocks.len();
    let order = crate::ir::reverse_postorder(&p.blocks);
    let mut rpo = vec![usize::MAX; n];
    for (pos, &b) in order.iter().enumerate() {
        rpo[b] = pos;
    }

    let mut max_val = 0u32;
    for &(_, v) in &p.inputs {
        max_val = max_val.max(v.0);
    }
    for block in &p.blocks {
        for phi in &block.phis {
            max_val = max_val.max(phi.value.0);
            for &a in &phi.args {
                max_val = max_val.max(a.0);
            }
        }
        for inst in &block.insts {
            for &(_, v) in inst.reads.iter().chain(&inst.writes) {
                max_val = max_val.max(v.0);
            }
        }
    }
    let bound = max_val as usize + 1;
    let mut home = vec![usize::MAX; bound];
    let mut escape = vec![false; bound];

    // Partition reachable blocks in RPO into bounded acyclic regions.
    let mut ranges = Vec::new();
    let mut range = Range {
        first: 0,
        end: 0,
        has_select: false,
    };
    let mut tests = 0usize;
    for (pos, &b) in order.iter().enumerate() {
        let looped = p.blocks[b]
            .preds
            .iter()
            .any(|&pred| rpo[pred] != usize::MAX && rpo[pred] >= pos);
        if pos > range.first && (tests >= 144 || pos - range.first >= 64 || looped) {
            ranges.push(Range { end: pos, ..range });
            range = Range {
                first: pos,
                end: pos,
                has_select: false,
            };
            tests = 0;
        }
        for phi in &p.blocks[b].phis {
            home[phi.value.0 as usize] = range.first;
        }
        if matches!(st.exits[b], LaneExit::Branch { .. }) {
            tests += 1;
        }
        for (i, inst) in p.blocks[b].insts.iter().enumerate() {
            for &(_, w) in &inst.writes {
                home[w.0 as usize] = range.first;
            }
            let guarded = st
                .guards
                .get(b)
                .and_then(|g| g.get(i))
                .copied()
                .flatten()
                .is_some();
            let cndmask = inst.name() == "v_cndmask_b32"
                && matches!(&inst.fields, Fields::Valu(v) if v.dpp.is_none() && v.sdwa.is_none());
            if guarded || cndmask {
                range.has_select = true;
                tests += 1;
            }
        }
    }
    ranges.push(Range {
        end: order.len(),
        ..range
    });

    // Any value read outside its home region or by a looped / cross-region phi
    // is demanded on all lanes (conservative boundary).
    for &Range { first, end, .. } in &ranges {
        for (offset, &b) in order[first..end].iter().enumerate() {
            let pos = first + offset;
            let looped = p.blocks[b]
                .preds
                .iter()
                .any(|&pred| rpo[pred] != usize::MAX && rpo[pred] >= pos);
            for phi in &p.blocks[b].phis {
                for (k, &arg) in phi.args.iter().enumerate() {
                    let pred = p.blocks[b].preds[k];
                    let prpo = rpo[pred];
                    let in_region = prpo != usize::MAX && (first..pos).contains(&prpo);
                    let from = home[arg.0 as usize];
                    if from != usize::MAX && (from != first || looped || !in_region) {
                        escape[arg.0 as usize] = true;
                    }
                }
            }
            for inst in &p.blocks[b].insts {
                for &(_, r) in &inst.reads {
                    let from = home[r.0 as usize];
                    if from != usize::MAX && from != first {
                        escape[r.0 as usize] = true;
                    }
                }
            }
        }
    }

    let mut guards: HashMap<Value, GuardCollapse> = HashMap::new();
    let mut cndmasks: HashMap<(usize, usize), CndmaskCollapse> = HashMap::new();
    let mut needs = vec![FALSE; bound];
    let mut bdd = Bdd::with_limit(node_limit);

    for Range {
        first,
        end,
        has_select,
    } in ranges
    {
        if !has_select {
            continue;
        }
        // Initialize region-local demands from global escape flags.
        for &b in &order[first..end] {
            for phi in &p.blocks[b].phis {
                let idx = phi.value.0 as usize;
                needs[idx] = if escape[idx] { TRUE } else { FALSE };
            }
            for inst in &p.blocks[b].insts {
                for &(_, w) in &inst.writes {
                    let idx = w.0 as usize;
                    needs[idx] = if escape[idx] { TRUE } else { FALSE };
                }
            }
        }

        bdd.reset();
        let mut paths = vec![TRUE; end - first];
        for (offset, &b) in order[first..end].iter().enumerate() {
            let pos = first + offset;
            let preds = &p.blocks[b].preds;
            let mut has_reach = false;
            let mut all_in_region = true;
            for &pred in preds {
                let prpo = rpo[pred];
                if prpo != usize::MAX {
                    has_reach = true;
                    if !(first..pos).contains(&prpo) {
                        all_in_region = false;
                        break;
                    }
                }
            }
            if pos > first && has_reach && all_in_region {
                let mut path = FALSE;
                for &pred in preds {
                    let prpo = rpo[pred];
                    if prpo != usize::MAX {
                        let incoming = edge_cond(&mut bdd, st, pred, b, paths[prpo - first]);
                        path = bdd.or(path, incoming).unwrap_or(TRUE);
                    }
                }
                paths[offset] = path;
            } else {
                paths[offset] = bdd.import(&st.bools, st.reach[b]).unwrap_or(TRUE);
            }
        }

        let demand = |bdd: &mut Bdd, needs: &mut [Bit], v: Value, active: Bit| {
            let idx = v.0 as usize;
            if home[idx] == first && needs[idx] != TRUE && active != FALSE {
                needs[idx] = bdd.or(needs[idx], active).unwrap_or(TRUE);
            }
        };

        for offset in (0..end - first).rev() {
            let pos = first + offset;
            let b = order[pos];
            let bpath = paths[offset];
            for (i, inst) in p.blocks[b].insts.iter().enumerate().rev() {
                if super::sites::Synthetic::of(&inst.machine).is_some()
                    || is_cross_lane_or_barrier(inst)
                {
                    for &(_, r) in &inst.reads {
                        demand(&mut bdd, &mut needs, r, TRUE);
                    }
                    continue;
                }
                let guard_bool = st.guards.get(b).and_then(|g| g.get(i)).copied().flatten();
                if is_pure_per_lane_store(inst) {
                    let active = match guard_bool.and_then(|g| bdd.import(&st.bools, g)) {
                        Some(gb) => bdd.and(bpath, gb).unwrap_or(bpath),
                        None => bpath,
                    };
                    for &(_, r) in &inst.reads {
                        demand(&mut bdd, &mut needs, r, active);
                    }
                    continue;
                }
                if !is_pure_per_lane_vgpr_def(inst) {
                    for &(_, r) in &inst.reads {
                        demand(&mut bdd, &mut needs, r, TRUE);
                    }
                    continue;
                }

                // Special case: `v_cndmask_b32` carries both an optional EXEC guard
                // select and an inner per-lane mask select.
                if inst.name() == "v_cndmask_b32"
                    && let Fields::Valu(v) = &inst.fields
                    && v.dpp.is_none()
                    && v.sdwa.is_none()
                    && let Some(Operand::Vector { reg, dwords: 1 }) = v.dst
                    && let Some(w) = inst.write(Reg::V(reg))
                {
                    let needed = needs[w.0 as usize];
                    if needed == FALSE {
                        continue;
                    }
                    let active = bdd.and(needed, bpath).unwrap_or(needed);
                    if active == FALSE {
                        continue;
                    }
                    let inner_active = if let Some(g) = guard_bool {
                        if let Some(gb) = bdd.import(&st.bools, g) {
                            let g_yes = bdd.and(active, gb).unwrap_or(active);
                            let g_no = bdd
                                .not(gb)
                                .and_then(|ng| bdd.and(active, ng))
                                .unwrap_or(active);
                            if g_no == FALSE {
                                guards.insert(w, GuardCollapse::TakeNew);
                            } else if g_yes == FALSE {
                                guards.insert(w, GuardCollapse::TakeOld);
                            }
                            if let Some(old) = inst.read(Reg::V(reg)) {
                                demand(&mut bdd, &mut needs, old, g_no);
                            }
                            g_yes
                        } else {
                            if let Some(old) = inst.read(Reg::V(reg)) {
                                demand(&mut bdd, &mut needs, old, active);
                            }
                            active
                        }
                    } else {
                        active
                    };

                    let mask_val = v.src.get(2).and_then(|op| operand_value(inst, op));
                    let mask_bit = mask_val
                        .and_then(|m| st.masks.get(&m).copied())
                        .and_then(|mb| bdd.import(&st.bools, mb));
                    if let Some(mb) = mask_bit {
                        let m_yes = bdd.and(inner_active, mb).unwrap_or(inner_active);
                        let m_no = bdd
                            .not(mb)
                            .and_then(|nm| bdd.and(inner_active, nm))
                            .unwrap_or(inner_active);
                        if m_no == FALSE {
                            cndmasks.insert((b, i), CndmaskCollapse::TakeTrue);
                        } else if m_yes == FALSE {
                            cndmasks.insert((b, i), CndmaskCollapse::TakeFalse);
                        }
                        if let Some(op1) = v.src.get(1)
                            && let Some(v1) = operand_value(inst, op1)
                        {
                            demand(&mut bdd, &mut needs, v1, m_yes);
                        }
                        if let Some(op0) = v.src.first()
                            && let Some(v0) = operand_value(inst, op0)
                        {
                            demand(&mut bdd, &mut needs, v0, m_no);
                        }
                        if m_yes != FALSE
                            && m_no != FALSE
                            && let Some(mv) = mask_val
                        {
                            demand(&mut bdd, &mut needs, mv, inner_active);
                        }
                    } else {
                        for op in &v.src {
                            if let Some(rv) = operand_value(inst, op) {
                                demand(&mut bdd, &mut needs, rv, inner_active);
                            }
                        }
                    }
                    continue;
                }

                // General pure per-lane VGPR-writing instruction.
                let can_collapse_guard = !is_partial_or_special_write(inst);
                let rmw_dst = reads_dst_as_input(inst);
                let has_non_vgpr_write = inst
                    .writes
                    .iter()
                    .any(|&(r, _)| !matches!(r, Reg::V(_)));
                let mut op_demand = if has_non_vgpr_write { TRUE } else { FALSE };
                let mut guard_bit: Option<Option<Bit>> = None;

                for &(r, w) in &inst.writes {
                    let Reg::V(reg) = r else { continue };
                    let needed = needs[w.0 as usize];
                    if needed == FALSE {
                        continue;
                    }
                    let active = bdd.and(needed, bpath).unwrap_or(needed);
                    if active == FALSE {
                        continue;
                    }
                    if guard_bool.is_some() {
                        let gb_opt = *guard_bit.get_or_insert_with(|| {
                            if can_collapse_guard {
                                guard_bool.and_then(|g| bdd.import(&st.bools, g))
                            } else {
                                None
                            }
                        });
                        if let Some(gb) = gb_opt {
                            let g_yes = bdd.and(active, gb).unwrap_or(active);
                            let g_no = bdd
                                .not(gb)
                                .and_then(|ng| bdd.and(active, ng))
                                .unwrap_or(active);
                            if g_no == FALSE {
                                guards.insert(w, GuardCollapse::TakeNew);
                            } else if g_yes == FALSE {
                                guards.insert(w, GuardCollapse::TakeOld);
                            }
                            if let Some(old) = inst.read(Reg::V(reg)) {
                                demand(&mut bdd, &mut needs, old, g_no);
                                if rmw_dst {
                                    demand(&mut bdd, &mut needs, old, g_yes);
                                }
                            }
                            op_demand = bdd.or(op_demand, g_yes).unwrap_or(TRUE);
                        } else {
                            if let Some(old) = inst.read(Reg::V(reg)) {
                                demand(&mut bdd, &mut needs, old, active);
                            }
                            op_demand = bdd.or(op_demand, active).unwrap_or(TRUE);
                        }
                    } else {
                        if rmw_dst
                            && let Some(old) = inst.read(Reg::V(reg))
                        {
                            demand(&mut bdd, &mut needs, old, active);
                        }
                        op_demand = bdd.or(op_demand, active).unwrap_or(TRUE);
                    }
                }

                if op_demand != FALSE && !inst.reads.is_empty() {
                    let op_regs = crate::ir::operand_reads(p, inst);
                    for &(r, rv) in &inst.reads {
                        if op_regs.contains(&r) {
                            demand(&mut bdd, &mut needs, rv, op_demand);
                        }
                    }
                }
            }

            for phi in &p.blocks[b].phis {
                let needed = needs[phi.value.0 as usize];
                if needed == FALSE {
                    continue;
                }
                let active = bdd.and(needed, bpath).unwrap_or(needed);
                for (k, &arg) in phi.args.iter().enumerate() {
                    let pred = p.blocks[b].preds[k];
                    let prpo = rpo[pred];
                    if prpo != usize::MAX && (first..pos).contains(&prpo) {
                        let ec = edge_cond(&mut bdd, st, pred, b, paths[prpo - first]);
                        let mask = bdd.and(active, ec).unwrap_or(active);
                        demand(&mut bdd, &mut needs, arg, mask);
                    } else {
                        demand(&mut bdd, &mut needs, arg, TRUE);
                    }
                }
            }
        }
    }

    LaneValues { guards, cndmasks }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(words: &[u32]) -> (Program, Structured) {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let p = crate::ir::build(&bytes, false, 16).unwrap();
        let st = crate::structure::structure(&p).unwrap();
        (p, st)
    }

    #[test]
    fn redundant_exec_guard_select_collapses_when_consumer_shares_guard() {
        // Wave32 straight-line masked sequence (wave-wide EXEC without branch):
        //   v_cmp_gt_f32 vcc_lo, v0, 0.0    ; VOPC op 0x04, vsrc1=0, src0=128 (0)
        //   s_and_saveexec_b32 s0, vcc_lo   ; SOP1 op 0x3c, sdst=0, ssrc0=106
        //   v_add_f32 v1, v0, 1.0           ; guarded by vcc_lo -> ONLY used by next guarded op!
        //   v_mul_f32 v2, v1, 2.0           ; guarded by vcc_lo -> exported
        //   s_mov_b32 exec_lo, s0           ; restore exec
        //   exp mrt0, v2, v2, v2, v2 done
        //   s_endpgm
        let words = [
            (0x3e << 25) | (0x04 << 17) | (0 << 9) | 128,
            0xbe80_3c6a,
            (0x03 << 25) | (1 << 17) | (0 << 9) | 242,
            (0x08 << 25) | (2 << 17) | (1 << 9) | 244,
            0xbefe_0300,
            0xf800_080f,
            0x0202_0202,
            0xbf81_0000,
        ];
        let (p, st) = build(&words);
        assert!(
            st.guards[0][2].is_some() && st.guards[0][3].is_some(),
            "both masked VALU writes carry EXEC guards"
        );
        let lv = analyze(&p, &st);
        let v1_val = p.blocks[0].insts[2].write(Reg::V(1)).unwrap();
        let v2_val = p.blocks[0].insts[3].write(Reg::V(2)).unwrap();
        assert_eq!(
            lv.guard_collapse(v1_val),
            GuardCollapse::TakeNew,
            "v1 is only observed under the identical EXEC guard, so its Select collapses"
        );
        assert_eq!(
            lv.guard_collapse(v2_val),
            GuardCollapse::Keep,
            "v2 is exported after EXEC restore, so its Select must stay"
        );
    }

    #[test]
    fn disjoint_exec_guard_select_collapses_to_old_value() {
        // Wave32 if/else masked sequence without branching:
        //   v_cmp_gt_f32 vcc_lo, v0, 0.0    ; VOPC op 0x04
        //   s_and_saveexec_b32 s0, vcc_lo   ; EXEC = vcc_lo
        //   v_add_f32 v1, v0, 1.0           ; written ONLY when vcc_lo == true
        //   s_xor_b32 exec_lo, exec_lo, s0  ; SOP2 op 0x12: EXEC = !vcc_lo
        //   v_mul_f32 v2, v1, 2.0           ; reads v1 ONLY when !vcc_lo (so v1's new arm is never seen!)
        //   s_mov_b32 exec_lo, s0           ; restore exec
        //   exp mrt0, v2, v2, v2, v2 done
        //   s_endpgm
        let words = [
            (0x3e << 25) | (0x04 << 17) | (0 << 9) | 128,
            0xbe80_3c6a,
            (0x03 << 25) | (1 << 17) | (0 << 9) | 242,
            0x897e_007e, // s_xor_b32 exec_lo, exec_lo, s0 (SOP2 op 0x12, sdst=126, ssrc1=0, ssrc0=126)
            (0x08 << 25) | (2 << 17) | (1 << 9) | 244,
            0xbefe_0300,
            0xf800_080f,
            0x0202_0202,
            0xbf81_0000,
        ];
        let (p, st) = build(&words);
        let lv = analyze(&p, &st);
        let v1_val = p.blocks[0].insts[2].write(Reg::V(1)).unwrap();
        assert_eq!(
            lv.guard_collapse(v1_val),
            GuardCollapse::TakeOld,
            "v1 is only observed on the negated-guard arm, so its Select collapses to old"
        );
    }

    #[test]
    fn cndmask_collapses_under_known_branch_condition() {
        //   v_cmp_gt_f32 vcc_lo, v0, 0.0
        //   s_cbranch_vccz +3 (skip to end)
        //   v_cndmask_b32 v1, v2, v3, vcc_lo  ; VOP2 op 0x01, vdst=1, vsrc1=3, src0=256+2
        //   exp mrt0, v1, v1, v1, v1 done
        // end:
        //   s_endpgm
        let words = [
            (0x3e << 25) | (0x04 << 17) | (0 << 9) | 128,
            0xbf86_0003,
            (0x01 << 25) | (1 << 17) | (3 << 9) | (256 + 2),
            0xf800_080f,
            0x0101_0101,
            0xbf81_0000,
        ];
        let (p, st) = build(&words);
        let lv = analyze(&p, &st);
        assert_eq!(
            lv.cndmask_collapse(1, 0),
            CndmaskCollapse::TakeTrue,
            "on the vccnz fallthrough arm, v_cndmask_b32 collapses to src1"
        );
    }

    #[test]
    fn cyclic_loop_stays_conservative_and_keeps_guard_select() {
        // A loop where v1 is written under an EXEC guard and carried back via phi:
        // preheader (block 0):
        //   s_mov_b32 s1, 4
        // head (block 1):
        //   v_cmp_gt_f32 vcc_lo, v0, 0.0
        //   s_and_saveexec_b32 s0, vcc_lo
        //   v_add_f32 v1, v1, 1.0
        //   s_mov_b32 exec_lo, s0
        //   s_sub_i32 s1, s1, 1
        //   s_cbranch_scc1 head
        // exit (block 2):
        //   exp mrt0, v1, v1, v1, v1 done
        //   s_endpgm
        let words = [
            0xbe81_0384, // s_mov_b32 s1, 4
            (0x3e << 25) | (0x04 << 17) | (0 << 9) | 128,
            0xbe80_3c6a,
            (0x03 << 25) | (1 << 17) | (1 << 9) | 242,
            0xbefe_0300,
            0x8181_8101, // s_sub_i32 s1, s1, 1
            0xbf85_fffa, // s_cbranch_scc1 -6 (back to offset 4, block 1)
            0xf800_080f,
            0x0101_0101,
            0xbf81_0000,
        ];
        let (p, st) = build(&words);
        let lv = analyze(&p, &st);
        let v1_val = p.blocks[1].insts[2].write(Reg::V(1)).unwrap();
        assert_eq!(
            lv.guard_collapse(v1_val),
            GuardCollapse::Keep,
            "loop-carried VGPR guarded write must stay conservative"
        );
    }

    #[test]
    fn node_budget_overflow_fails_safely_to_keep() {
        let words = [
            (0x3e << 25) | (0x04 << 17) | (0 << 9) | 128,
            0xbe80_3c6a,
            (0x03 << 25) | (1 << 17) | (0 << 9) | 242,
            (0x08 << 25) | (2 << 17) | (1 << 9) | 244,
            0xbefe_0300,
            0xf800_080f,
            0x0202_0202,
            0xbf81_0000,
        ];
        let (p, st) = build(&words);
        // Budget of 2 nodes holds only FALSE and TRUE: every atom creation overflows.
        let lv = analyze_with_limit(&p, &st, 2);
        let v1_val = p.blocks[0].insts[2].write(Reg::V(1)).unwrap();
        assert_eq!(
            lv.guard_collapse(v1_val),
            GuardCollapse::Keep,
            "BDD overflow must fail closed and keep the select"
        );
    }
}
