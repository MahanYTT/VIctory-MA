//! A scalar bitwise instruction can pack a numeric word drawn from a join of
//! masks and numbers. Preserve the numeric operation when its inputs have
//! exact words in `MaskData::Console` mode.

use super::{Bin, Bool, Fields, LaneExit, Lower, MaskData, Operand, Reg, V, Val, Value};

impl Lower<'_> {
    pub(super) fn packed_mask_word(&mut self, value: Value) -> Option<V> {
        if self.mask_data != MaskData::Console {
            return None;
        }
        // A failed proof must not make an unrelated join live.
        let mut work = Vec::new();
        let result = self.scalar_bitwise_word(value, &mut 64, &mut work)?;
        // Once numeric phis are being filled, earlier phis may already have
        // substituted unused inputs; new dependencies can no longer be retained.
        if self.data_phis.is_empty() && work.iter().any(|v| !self.packed_phis.contains(v)) {
            return None;
        }
        while let Some(input) = work.pop() {
            if let Some(&(b, i)) = self.phi_at.get(&input)
                && self.packed_phis.insert(input)
            {
                self.read_phis.insert(input);
                let block = &self.x.p.blocks[b];
                for (&arg, &from) in block.phis[i].args.iter().zip(&block.preds) {
                    if !self.impossible_forward_edge(from, b) {
                        work.push(arg);
                    }
                }
            }
        }
        self.vals.insert(value, Val::I32(result));
        Some(result)
    }

    fn scalar_bitwise_word(
        &mut self,
        value: Value,
        budget: &mut u32,
        phis: &mut Vec<Value>,
    ) -> Option<V> {
        *budget = budget.checked_sub(1)?;
        if let Some(&Val::I32(word)) = self.vals.get(&value) {
            if self.phi_at.contains_key(&value) {
                phis.push(value);
            }
            return Some(word);
        }
        let &block = self.def_block.get(&value)?;
        let inst = self.x.p.blocks[block]
            .insts
            .iter()
            .find(|i| i.writes.iter().any(|w| w.1 == value))?;
        let Fields::Sop {
            dst: Some(Operand::Scalar { code: dest, .. }),
            src,
            ..
        } = &inst.fields
        else {
            return None;
        };
        if inst.write(Reg::S(*dest)) != Some(value) {
            return None;
        }
        let op = match inst.name() {
            "s_and_b32" => Bin::And,
            "s_or_b32" => Bin::Or,
            "s_xor_b32" => Bin::Xor,
            _ => return None,
        };
        let [a, b] = src.as_slice() else { return None };
        let mut arg = |this: &mut Self, op: &Operand| match *op {
            Operand::Literal(k) => Some(this.s.m.i32(k)),
            Operand::Const(k) => crate::resource::inline(k).map(|v| this.s.m.i32(v)),
            Operand::Scalar { code, .. } => {
                this.scalar_bitwise_word(inst.read(Reg::S(code))?, budget, phis)
            }
            _ => None,
        };
        let at = if block == self.cur_ir {
            self.cur
        } else {
            self.tail[block]?
        };
        let x = arg(self, a)?;
        let y = arg(self, b)?;
        Some(self.s.m.bin(at, op, x, y))
    }

    /// A scalar word at a join need not come from an edge no lane can take.
    /// Only ordinary forward branches qualify: a loop limit can force an exit.
    pub(super) fn impossible_forward_edge(&self, from: usize, to: usize) -> bool {
        let LaneExit::Branch {
            when,
            taken,
            not_taken,
        } = self.x.st.exits[from]
        else {
            return false;
        };
        if taken == not_taken
            || self.x.st.wide.contains(&from)
            || self.rpo[taken] <= self.rpo[from]
            || self.rpo[not_taken] <= self.rpo[from]
        {
            return false;
        }
        (when == Bool::FALSE && to == taken) || (when == Bool::TRUE && to == not_taken)
    }
}

#[cfg(test)]
mod tests {
    use crate::native::{ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource};

    #[test]
    fn a_packed_scalar_id_from_a_reused_mask_register_lowers_and_validates() {
        const S_ENDPGM: u32 = 0xBF81_0000;
        let words = [
            0xBE84_0300,
            0xBE85_0380, // s[4:5] = output table
            0xF408_0402,
            0xFA00_0000, // s[16:19] = output UAV
            0xBE8A_037E, // s10 = initial exec
            0xBE8C_3C0A, // s_and_saveexec_b32 s12, s10
            0xBF88_0001, // s_cbranch_execz merge (never taken)
            0xBE8A_0301, // s10 = packed scalar input
            0xBEFE_030C, // merge: restore exec
            0xD4C2_0006,
            0x0002_0080, // v_cmp_eq_u32 s6, 0, v0
            0xBE8E_3C06, // s_and_saveexec_b32 s14, s6
            0xBF88_0007, // only lane zero uses the packed word
            0x870B_FF0A,
            0x001F_FFFF, // s11 = lower 21 bits
            0x880D_FF0B,
            0xDAE0_0000, // s13 = upper field | s11
            0x7E02_020D, // v1 = s13
            0xE070_1000,
            0x8004_0100, // buffer_store_dword v1, v0, s[16:19]
            0xBEFE_030E, // restore exec
            S_ENDPGM,
        ];
        let native = NativeProgram {
            stage: HwStage::Cs,
            wave64: false,
            vgprs: 4,
            layout: vec![
                RootParam {
                    root: RootType::Table,
                    table_offset_dwords: 0,
                    sgprs: 1,
                    base_register: 0,
                    user_data: 0,
                    slot: 0,
                },
                RootParam {
                    root: RootType::Constants,
                    table_offset_dwords: 0,
                    sgprs: 1,
                    base_register: 0,
                    user_data: 1,
                    slot: 1,
                },
            ],
            used: vec![UsedResource {
                kind: ResourceType::Uav,
                root: RootType::Table,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 0,
                dwords: 4,
                user_data: 0,
                slot: 0,
            }],
            io: StageIo::Cs(ComputeIo {
                rsrc2: 7 << 1,
                threads: [32, 1, 1],
            }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        let p = crate::ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
        let st = crate::structure::structure(&p).expect("structure");
        let res = crate::resource::track(&p, &native.layout, native.stage, Some(&st))
            .expect("resource::track");
        let stage_io = crate::io::raise(&p, &native).expect("io::raise");
        let c = crate::dxbc::Container {
            digest: [0; 16],
            version: (0, 0),
            size: 0,
            parts: Vec::new(),
            raw: &[],
        };
        let mut shader = crate::emit::emit(&c, &native, &p, &st, &stage_io, &res)
            .expect("packed scalar mask register must lower cleanly");
        assert!(!shader.dxil.is_empty());
        #[cfg(windows)]
        if let Ok(mut validator) = crate::emit::validator::Validator::load(
            crate::emit::validator::Validator::default_path().as_deref(),
        ) {
            validator.validate(&mut shader.dxil).expect("DXIL validation failed");
        }
    }
}
