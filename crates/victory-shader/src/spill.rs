//! The spilled user-data table of a compute program.
//!
//! A compute program has as many user SGPRs as `COMPUTE_PGM_RSRC2` says. A
//! root signature that needs more dwords than that keeps none of its
//! parameters in registers: user-data dwords 0 and 1 then hold the 40-bit
//! address of a table in memory (`s0`, and `s1 & 0xff` as bits 32-39), and
//! the parameter the layout declares at user-data index N (16 or above) is
//! at byte `4 * (N - 16)` of that table. The code reads it with
//! `s_load_dword*` through that pointer. (Every compute program of the
//! console's ray-tracing structure builder, `XboxBvhBuilder.dll`, is of this
//! kind; measured there: 118 of 118 such loads land on a declared parameter.)
//!
//! [`user_data`] rewrites those loads away: each dword they read becomes the
//! entry value of the SGPR its user-data index names, as if the parameter
//! had arrived in a register. Resource tracking and lowering then treat a
//! spilled parameter like any other (the host binds user data by root slot
//! and dword, not by register).

use crate::ShaderError;
use crate::gfx10::{Fields, NULL, Operand};
use crate::ir::{self, Program, Reg, Value};
use crate::native::{HwStage, NativeProgram, StageIo};

/// The user-data index of the table's first dword.
const FIRST: u32 = 16;

/// [`ir::build`] of `native`'s code as the hardware runs it, with the loads
/// of a spilled user-data table rewritten ([`user_data`]).
pub fn build(native: &NativeProgram) -> Result<Program, ShaderError> {
    let _zone = victory_tracy::zone!("shader: build IR");
    let mut p = ir::build(&native.patched_code_cow(), native.wave64, native.vgprs)?;
    user_data(&mut p, native);
    Ok(p)
}

/// Whether `native` is a compute program that keeps its root parameters in
/// a spilled user-data table (see the module): the entries no register
/// holds, as (first user-data index, dwords), if the table starts at index
/// 16 and the program has the two registers of its address.
fn spilled(native: &NativeProgram) -> Option<Vec<(u32, u32)>> {
    let StageIo::Cs(cs) = &native.io else {
        return None;
    };
    if native.stage != HwStage::Cs {
        return None;
    }
    let registers = u32::from(cs.user_sgprs());
    let spilled: Vec<(u32, u32)> = native
        .layout
        .iter()
        .filter(|e| e.sgprs > 0 && u32::from(e.user_data) >= registers)
        .map(|e| (u32::from(e.user_data), e.sgprs))
        .collect();
    // Only the one arrangement seen: the table starts at index 16.
    (spilled.iter().map(|e| e.0).min() == Some(FIRST) && registers >= 2).then_some(spilled)
}

/// Whether `native` reads its root parameters from a spilled user-data
/// table. (In the title exactly the compute programs of the
/// console's ray-tracing structure builder do.)
pub fn is_spilled(native: &NativeProgram) -> bool {
    spilled(native).is_some()
}

/// Rewrites the loads of `native`'s spilled user-data table in `p`; returns
/// how many loads it replaced. Nothing changes unless the program is a
/// compute program whose layout has entries past its user SGPRs, the first
/// at index 16. A load is left alone (and resource tracking then refuses it
/// as before) when its offset is not a constant on a dword, or when a dword
/// it reads and the program uses is in no layout entry.
pub fn user_data(p: &mut Program, native: &NativeProgram) -> usize {
    let Some(spilled) = spilled(native) else {
        return 0;
    };
    let entry = |reg: Reg, p: &Program| p.inputs.iter().find(|i| i.0 == reg).map(|i| i.1);
    let (Some(low), Some(high)) = (entry(Reg::S(0), p), entry(Reg::S(1), p)) else {
        return 0;
    };

    let mut next_opt: Option<u32> = Some(0);
    let mut bump = |v: Value| {
        if let Some(cur) = next_opt {
            next_opt = v.0.checked_add(1).map(|n| cur.max(n));
        }
    };
    for &(_, v) in &p.inputs {
        bump(v);
    }
    for block in &p.blocks {
        for phi in &block.phis {
            bump(phi.value);
            for &v in &phi.args {
                bump(v);
            }
        }
        for inst in &block.insts {
            for &(_, v) in &inst.writes {
                bump(v);
            }
            for &(_, v) in &inst.reads {
                bump(v);
            }
        }
    }

    // Dense path for normal SSA value IDs (`next <= 1 Mi`): zero HashSets/HashMaps,
    // O(1) role lookups, candidate-only copy fixpoint, and O(N) refcounted DCE.
    const DENSE_LIMIT: u32 = 1 << 20;
    if let Some(mut next) = next_opt.filter(|&n| n <= DENSE_LIMIT) {
        const ROLE_LOW: u8 = 1;
        const ROLE_HIGH: u8 = 2;
        const ROLE_RAW_HIGH: u8 = 4;

        let mut roles = vec![0u8; next as usize];
        roles[low.0 as usize] |= ROLE_LOW;
        roles[high.0 as usize] |= ROLE_RAW_HIGH;
        let mut any_high = false;

        let mut forming: Vec<(usize, usize)> = Vec::new();
        let mut candidates: Vec<(usize, usize)> = Vec::new();
        for (b, block) in p.blocks.iter().enumerate() {
            for (i, inst) in block.insts.iter().enumerate() {
                let Fields::Sop { dst, src, .. } = &inst.fields else {
                    continue;
                };
                let Some(Operand::Scalar { code: d, .. }) = *dst else {
                    continue;
                };
                let Some(out) = inst.write(Reg::S(d)) else {
                    continue;
                };
                let read = |op: &Operand| match *op {
                    Operand::Scalar { code, .. } if code != NULL => inst.read(Reg::S(code)),
                    _ => None,
                };
                let role = match (inst.name(), &src[..]) {
                    ("s_mov_b32", [s]) => {
                        candidates.push((b, i));
                        match read(s) {
                            Some(v) if (roles[v.0 as usize] & ROLE_LOW) != 0 => ROLE_LOW,
                            Some(v) if (roles[v.0 as usize] & ROLE_HIGH) != 0 => ROLE_HIGH,
                            Some(v) if (roles[v.0 as usize] & ROLE_RAW_HIGH) != 0 => ROLE_RAW_HIGH,
                            _ => 0,
                        }
                    }
                    ("s_and_b32", [x, y]) => {
                        let masked = |a: &Operand, m: &Operand| matches!(*m, Operand::Literal(0xff)) && read(a).is_some();
                        if masked(x, y) || masked(y, x) {
                            candidates.push((b, i));
                        }
                        let is_raw = |a: &Operand, m: &Operand| {
                            matches!(*m, Operand::Literal(0xff))
                                && read(a).is_some_and(|v| (roles[v.0 as usize] & ROLE_RAW_HIGH) != 0)
                        };
                        if is_raw(x, y) || is_raw(y, x) { ROLE_HIGH } else { 0 }
                    }
                    _ => 0,
                };
                if role != 0 && (roles[out.0 as usize] & role) == 0 {
                    roles[out.0 as usize] |= role;
                    if role == ROLE_HIGH {
                        any_high = true;
                    }
                    forming.push((b, i));
                }
            }
        }
        // Subsequent fixpoint passes touch only `s_mov_b32`/`s_and_b32` candidate sites.
        loop {
            let mut changed = false;
            for &(b, i) in &candidates {
                let inst = &p.blocks[b].insts[i];
                let Fields::Sop { dst, src, .. } = &inst.fields else {
                    continue;
                };
                let Some(Operand::Scalar { code: d, .. }) = *dst else {
                    continue;
                };
                let Some(out) = inst.write(Reg::S(d)) else {
                    continue;
                };
                let read = |op: &Operand| match *op {
                    Operand::Scalar { code, .. } if code != NULL => inst.read(Reg::S(code)),
                    _ => None,
                };
                let role = match (inst.name(), &src[..]) {
                    ("s_mov_b32", [s]) => match read(s) {
                        Some(v) if (roles[v.0 as usize] & ROLE_LOW) != 0 => ROLE_LOW,
                        Some(v) if (roles[v.0 as usize] & ROLE_HIGH) != 0 => ROLE_HIGH,
                        Some(v) if (roles[v.0 as usize] & ROLE_RAW_HIGH) != 0 => ROLE_RAW_HIGH,
                        _ => 0,
                    },
                    ("s_and_b32", [x, y]) => {
                        let is_raw = |a: &Operand, m: &Operand| {
                            matches!(*m, Operand::Literal(0xff))
                                && read(a).is_some_and(|v| (roles[v.0 as usize] & ROLE_RAW_HIGH) != 0)
                        };
                        if is_raw(x, y) || is_raw(y, x) { ROLE_HIGH } else { 0 }
                    }
                    _ => 0,
                };
                if role != 0 && (roles[out.0 as usize] & role) == 0 {
                    roles[out.0 as usize] |= role;
                    if role == ROLE_HIGH {
                        any_high = true;
                    }
                    forming.push((b, i));
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        if !any_high {
            return 0;
        }

        let mut read_somewhere = vec![false; next as usize];
        for block in &p.blocks {
            for phi in &block.phis {
                for &v in &phi.args {
                    read_somewhere[v.0 as usize] = true;
                }
            }
            for inst in &block.insts {
                for &(_, v) in &inst.reads {
                    read_somewhere[v.0 as usize] = true;
                }
            }
        }

        let mut sgpr_in: [Option<Value>; 106] = [None; 106];
        for &(reg, v) in &p.inputs {
            if let Reg::S(code) = reg
                && (code as usize) < sgpr_in.len()
                && sgpr_in[code as usize].is_none()
            {
                sgpr_in[code as usize] = Some(v);
            }
        }
        let mut new_inputs: Vec<(Reg, Value)> = Vec::new();
        let mut replacements: Vec<(Value, Value)> = Vec::new();
        let mut gone: Vec<(usize, usize)> = Vec::new();
        let mut dwords: Vec<(u8, Value)> = Vec::new();

        for (b, block) in p.blocks.iter().enumerate() {
            'insts: for (i, inst) in block.insts.iter().enumerate() {
                let Fields::Smem {
                    data: Some(Operand::Scalar { code: first, .. }),
                    base: Operand::Scalar { code: base, .. },
                    offset,
                    soffset,
                    ..
                } = inst.fields
                else {
                    continue;
                };
                if !inst.name().starts_with("s_load_dword")
                    || !matches!(soffset, Operand::Scalar { code: NULL, .. } | Operand::Const(128))
                    || offset < 0
                    || offset % 4 != 0
                    || !inst.read(Reg::S(base)).is_some_and(|v| (roles[v.0 as usize] & ROLE_LOW) != 0)
                    || !base
                        .checked_add(1)
                        .and_then(|r| inst.read(Reg::S(r)))
                        .is_some_and(|v| (roles[v.0 as usize] & ROLE_HIGH) != 0)
                {
                    continue;
                }
                dwords.clear();
                for &(reg, v) in &inst.writes {
                    let Reg::S(code) = reg else {
                        continue 'insts;
                    };
                    let Some(k) = code.checked_sub(first) else {
                        continue 'insts;
                    };
                    let index = FIRST + offset as u32 / 4 + u32::from(k);
                    let declared = spilled.iter().any(|&(at, n)| index >= at && index < at + n);
                    if !declared {
                        if read_somewhere[v.0 as usize] {
                            continue 'insts;
                        }
                        continue;
                    }
                    let Ok(code) = u8::try_from(index) else {
                        continue 'insts;
                    };
                    if code > 105 {
                        continue 'insts;
                    }
                    dwords.push((code, v));
                }
                for &(code, v) in &dwords {
                    let value = match sgpr_in[code as usize] {
                        Some(existing) => existing,
                        None => {
                            let value = Value(next);
                            next += 1;
                            sgpr_in[code as usize] = Some(value);
                            new_inputs.push((Reg::S(code), value));
                            value
                        }
                    };
                    replacements.push((v, value));
                }
                gone.push((b, i));
            }
        }
        if gone.is_empty() {
            return 0;
        }
        p.inputs.extend(new_inputs);
        let mut remap = vec![u32::MAX; next as usize];
        for &(from, to) in &replacements {
            remap[from.0 as usize] = to.0;
        }
        for block in &mut p.blocks {
            for phi in &mut block.phis {
                for v in &mut phi.args {
                    let mapped = remap[v.0 as usize];
                    if mapped != u32::MAX {
                        *v = Value(mapped);
                    }
                }
            }
            for inst in &mut block.insts {
                for r in &mut inst.reads {
                    let mapped = remap[r.1.0 as usize];
                    if mapped != u32::MAX {
                        r.1 = Value(mapped);
                    }
                }
            }
        }

        // O(N) refcounted dead-code elimination for `gone` and `forming`.
        let mut block_base = Vec::with_capacity(p.blocks.len() + 1);
        block_base.push(0usize);
        for block in &p.blocks {
            block_base.push(block_base.last().unwrap() + block.insts.len());
        }
        let mut dropped = vec![false; *block_base.last().unwrap()];
        let mut use_count = vec![0u32; next as usize];
        for block in &p.blocks {
            for phi in &block.phis {
                for &v in &phi.args {
                    use_count[v.0 as usize] += 1;
                }
            }
            for inst in &block.insts {
                for &(_, v) in &inst.reads {
                    use_count[v.0 as usize] += 1;
                }
            }
        }
        let mark_drop = |b: usize, i: usize, dropped: &mut [bool], use_count: &mut [u32]| {
            let flat = block_base[b] + i;
            if !dropped[flat] {
                dropped[flat] = true;
                for &(_, v) in &p.blocks[b].insts[i].reads {
                    use_count[v.0 as usize] -= 1;
                }
            }
        };
        for &(b, i) in &gone {
            mark_drop(b, i, &mut dropped, &mut use_count);
        }
        loop {
            let mut changed = false;
            for &(b, i) in forming.iter().rev() {
                let flat = block_base[b] + i;
                if !dropped[flat]
                    && p.blocks[b].insts[i]
                        .writes
                        .iter()
                        .all(|w| use_count[w.1.0 as usize] == 0)
                {
                    mark_drop(b, i, &mut dropped, &mut use_count);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for (b, block) in p.blocks.iter_mut().enumerate() {
            let base = block_base[b];
            let mut i = 0;
            block.insts.retain(|_| {
                let keep = !dropped[base + i];
                i += 1;
                keep
            });
        }
        p.inputs
            .retain(|&(reg, v)| !matches!(reg, Reg::S(0 | 1)) || use_count[v.0 as usize] > 0);
        return gone.len();
    }

    let mut next = p
        .inputs
        .iter()
        .map(|i| i.1)
        .chain(p.blocks.iter().flat_map(|b| {
            b.phis
                .iter()
                .map(|phi| phi.value)
                .chain(b.insts.iter().flat_map(|i| i.writes.iter().map(|w| w.1)))
        }))
        .map(|v| v.0.wrapping_add(1))
        .max()
        .unwrap_or(0);
    // Fallback for synthetic sparse Value IDs exceeding DENSE_LIMIT.
    let mut lows = vec![low];
    let mut highs: Vec<Value> = Vec::new();
    let mut raw_highs = vec![high];
    let mut forming: Vec<(usize, usize)> = Vec::new();
    loop {
        let mut changed = false;
        for (b, block) in p.blocks.iter().enumerate() {
            for (i, inst) in block.insts.iter().enumerate() {
                let Fields::Sop { dst, src, .. } = &inst.fields else {
                    continue;
                };
                let Some(Operand::Scalar { code: d, .. }) = *dst else {
                    continue;
                };
                let Some(out) = inst.write(Reg::S(d)) else {
                    continue;
                };
                let read = |op: &Operand| match *op {
                    Operand::Scalar { code, .. } if code != NULL => inst.read(Reg::S(code)),
                    _ => None,
                };
                let found = match (inst.name(), &src[..]) {
                    ("s_mov_b32", [s]) => match read(s) {
                        Some(v) if lows.contains(&v) => Some(&mut lows),
                        Some(v) if highs.contains(&v) => Some(&mut highs),
                        Some(v) if raw_highs.contains(&v) => Some(&mut raw_highs),
                        _ => None,
                    },
                    ("s_and_b32", [x, y]) => {
                        let masked = |a: &Operand, m: &Operand| {
                            matches!(*m, Operand::Literal(0xff))
                                && read(a).is_some_and(|v| raw_highs.contains(&v))
                        };
                        (masked(x, y) || masked(y, x)).then_some(&mut highs)
                    }
                    _ => None,
                };
                if let Some(set) = found
                    && !set.contains(&out)
                {
                    set.push(out);
                    forming.push((b, i));
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    if highs.is_empty() {
        return 0;
    }

    let mut read_somewhere = std::collections::HashSet::new();
    for block in &p.blocks {
        read_somewhere.extend(block.phis.iter().flat_map(|phi| phi.args.iter().copied()));
        read_somewhere.extend(block.insts.iter().flat_map(|i| i.reads.iter().map(|r| r.1)));
    }

    let mut replaced: std::collections::HashMap<Value, Value> = Default::default();
    let mut gone: Vec<(usize, usize)> = Vec::new();
    let mut inputs = p.inputs.clone();
    for (b, block) in p.blocks.iter().enumerate() {
        'insts: for (i, inst) in block.insts.iter().enumerate() {
            let Fields::Smem {
                data: Some(Operand::Scalar { code: first, .. }),
                base: Operand::Scalar { code: base, .. },
                offset,
                soffset,
                ..
            } = inst.fields
            else {
                continue;
            };
            if !inst.name().starts_with("s_load_dword")
                || !matches!(soffset, Operand::Scalar { code: NULL, .. } | Operand::Const(128))
                || offset < 0
                || offset % 4 != 0
                || !inst.read(Reg::S(base)).is_some_and(|v| lows.contains(&v))
                || !base
                    .checked_add(1)
                    .and_then(|r| inst.read(Reg::S(r)))
                    .is_some_and(|v| highs.contains(&v))
            {
                continue;
            }
            let mut dwords = Vec::new();
            for &(reg, v) in &inst.writes {
                let Reg::S(code) = reg else {
                    continue 'insts;
                };
                let Some(k) = code.checked_sub(first) else {
                    continue 'insts;
                };
                let index = FIRST + offset as u32 / 4 + u32::from(k);
                let declared = spilled.iter().any(|&(at, n)| index >= at && index < at + n);
                if !declared {
                    if read_somewhere.contains(&v) {
                        continue 'insts;
                    }
                    continue;
                }
                let Ok(code) = u8::try_from(index) else {
                    continue 'insts;
                };
                if code > 105 {
                    continue 'insts;
                }
                dwords.push((Reg::S(code), v));
            }
            for (reg, v) in dwords {
                let value = match inputs.iter().find(|e| e.0 == reg) {
                    Some(e) => e.1,
                    None => {
                        let value = Value(next);
                        next += 1;
                        inputs.push((reg, value));
                        value
                    }
                };
                replaced.insert(v, value);
            }
            gone.push((b, i));
        }
    }
    if gone.is_empty() {
        return 0;
    }
    p.inputs = inputs;
    let renamed = |v: &mut Value| {
        if let Some(&to) = replaced.get(v) {
            *v = to;
        }
    };
    for block in &mut p.blocks {
        for phi in &mut block.phis {
            phi.args.iter_mut().for_each(renamed);
        }
        for inst in &mut block.insts {
            inst.reads.iter_mut().for_each(|r| renamed(&mut r.1));
        }
    }
    let mut drop = gone.clone();
    loop {
        let read_somewhere = {
            let mut used = std::collections::HashSet::new();
            for (b, block) in p.blocks.iter().enumerate() {
                used.extend(block.phis.iter().flat_map(|phi| phi.args.iter().copied()));
                for (i, inst) in block.insts.iter().enumerate() {
                    if !drop.contains(&(b, i)) {
                        used.extend(inst.reads.iter().map(|r| r.1));
                    }
                }
            }
            used
        };
        let before = drop.len();
        for &site in &forming {
            let inst = &p.blocks[site.0].insts[site.1];
            if !drop.contains(&site) && inst.writes.iter().all(|w| !read_somewhere.contains(&w.1)) {
                drop.push(site);
            }
        }
        if drop.len() == before {
            break;
        }
    }
    for (b, block) in p.blocks.iter_mut().enumerate() {
        let mut i = 0;
        block.insts.retain(|_| {
            i += 1;
            !drop.contains(&(b, i - 1))
        });
    }
    let mut read = std::collections::HashSet::new();
    for block in &p.blocks {
        read.extend(block.phis.iter().flat_map(|phi| phi.args.iter().copied()));
        read.extend(block.insts.iter().flat_map(|i| i.reads.iter().map(|r| r.1)));
    }
    p.inputs
        .retain(|&(reg, v)| !matches!(reg, Reg::S(0 | 1)) || read.contains(&v));
    gone.len()
}
