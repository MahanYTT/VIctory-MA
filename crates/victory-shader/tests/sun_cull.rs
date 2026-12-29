//! Verification for the sun soft-shadow (`9991e29feaa26e3e`) per-lane cascade
//! early-cull patch in `emit/by_hash/sun_cull.rs`.
//!
//! Kept in `tests/`, not `src/`, so adding or updating tests never changes
//! `victory_shader::sources()` and leaves all unrelated cached shaders intact.

use victory_shader::gfx10::{self, Encoding, Fields, Instruction, Operand};

const SUN_CULL: (&[u32], &[u32]) = include!("../src/emit/by_hash/sun_cull.rs");

const LEN: usize = 11072;
const ENTRY: usize = 0x1864;
const RETURN: usize = 0x1874;
const BODY: usize = 0x2ab8;
const BODY_END: usize = 0x2b3c;
const LAST_ENDPGM: usize = 0x2ab4;
const S_NOP: u32 = 0xBF80_0000;

const VCC: usize = 106;
const TITLE_FLAG: usize = 12;
const TITLE_CLAMPED: usize = 64;
const TITLE_SCALE_1: usize = 16;
const TITLE_SCALE_3: usize = 24;
const CASCADE: usize = 37;
const EDGE_BLEND: usize = 45;

const LIMITS: [f32; 4] = [96.0, 24.0, 24.0, 8.0];
const OVERFLOW: f32 = 1.4;
const RESOLUTION: f32 = 2048.0;
const SUN_TAN: f32 = 0.004_625_155;
const BLOCKER_METRES: f32 = 30.0;

fn patched() -> Vec<Instruction> {
    let mut code: Vec<u8> = std::iter::repeat_n(S_NOP.to_le_bytes(), LEN / 4)
        .flatten()
        .collect();
    code[LAST_ENDPGM..LAST_ENDPGM + 4].copy_from_slice(&0xbf81_0000u32.to_le_bytes());
    for (from, to, words) in [(ENTRY, RETURN, SUN_CULL.0), (BODY, BODY_END, SUN_CULL.1)] {
        assert_eq!(to - from, 4 * words.len());
        assert!(to <= LEN);
        for (at, word) in (from..to).step_by(4).zip(words) {
            code[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
    }
    gfx10::decode(&code).unwrap()
}

#[derive(Clone, Copy, Debug)]
struct Cascades {
    raw: [f32; 4],
    scale: [f32; 4],
}

impl Cascades {
    fn from_radii(radii: [f32; 4]) -> Self {
        let scale = radii.map(|r| 1.0 / (2.0 * r));
        Self {
            raw: scale.map(|s| (SUN_TAN * BLOCKER_METRES * s * RESOLUTION).abs()),
            scale,
        }
    }

    fn from_ratios(ratios: [f32; 4]) -> Self {
        let raw = std::array::from_fn(|c| LIMITS[c] * if ratios[c] > 1.0 { ratios[c] } else { 0.5 });
        Self {
            raw,
            scale: raw.map(|r| r / (SUN_TAN * BLOCKER_METRES * RESOLUTION)),
        }
    }

    fn clamped(&self) -> [f32; 4] {
        std::array::from_fn(|c| self.raw[c].min(LIMITS[c]))
    }

    fn within_budget(&self, c: usize) -> bool {
        self.raw[c] / self.clamped()[c] <= OVERFLOW
    }

    fn mask(&self) -> u32 {
        (0..4).map(|c| u32::from(self.within_budget(c)) << c).sum()
    }

    fn title_flag(&self) -> u32 {
        u32::from(self.mask() == 0xf)
    }

    fn constant(&self, offset: i32) -> u32 {
        match offset {
            0x90 | 0xa0 | 0xb0 | 0xc0 => self.scale[(offset as usize - 0x90) / 16].to_bits(),
            0x60 | 0x64 | 0x68 | 0x6c => self.clamped()[(offset as usize - 0x60) / 4].to_bits(),
            _ => panic!("unexpected cascade constant {offset:#x}"),
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
struct Lane {
    s: [u32; 128],
    v: [u32; 64],
    scc: bool,
}

impl Lane {
    fn entering(k: &Cascades, title_flag: u32, cascade: u32, edge_blend: f32) -> Self {
        let mut lane = Self {
            s: std::array::from_fn(|i| 0xdead_0000 | i as u32),
            v: std::array::from_fn(|i| 0xbeef_0000 | i as u32),
            scc: false,
        };
        lane.s[126] = 1;
        lane.s[127] = 0;
        lane.s[TITLE_FLAG] = title_flag;
        lane.s[TITLE_SCALE_1] = k.scale[1].to_bits();
        lane.s[TITLE_SCALE_3] = k.scale[3].to_bits();
        for (c, texels) in k.clamped().into_iter().take(3).enumerate() {
            lane.s[TITLE_CLAMPED + c] = texels.to_bits();
        }
        lane.v[CASCADE] = cascade;
        lane.v[EDGE_BLEND] = edge_blend.to_bits();
        lane
    }

    fn read(&self, op: &Operand) -> u64 {
        match *op {
            Operand::Scalar { code, dwords: 1 } => self.s[code as usize].into(),
            Operand::Scalar { code, dwords: 2 } => {
                u64::from(self.s[code as usize]) | u64::from(self.s[code as usize + 1]) << 32
            }
            Operand::Vector { reg, dwords: 1 } => self.v[reg as usize].into(),
            Operand::Const(code @ 128..=192) => u64::from(code - 128),
            Operand::Literal(value) => value.into(),
            _ => panic!("unexpected source {op:?}"),
        }
    }

    fn write(&mut self, op: &Operand, value: u64) {
        match *op {
            Operand::Scalar { code, dwords } => {
                self.s[code as usize] = value as u32;
                if dwords == 2 {
                    self.s[code as usize + 1] = (value >> 32) as u32;
                }
            }
            Operand::Vector { reg, dwords: 1 } => self.v[reg as usize] = value as u32,
            _ => panic!("unexpected destination {op:?}"),
        }
    }

    fn sop(&mut self, name: &str, dst: Option<&Operand>, src: &[Operand]) {
        let at = |i: usize| self.read(&src[i]);
        match name {
            "s_cmp_eq_u32" => self.scc = at(0) == at(1),
            "s_cmp_ge_u32" => self.scc = at(0) >= at(1),
            "s_cselect_b64" => self.write(dst.unwrap(), if self.scc { at(0) } else { at(1) }),
            "s_or_b64" | "s_and_b64" => {
                let value = if name == "s_or_b64" { at(0) | at(1) } else { at(0) & at(1) };
                self.scc = value != 0;
                self.write(dst.unwrap(), value);
            }
            _ => panic!("unexpected {name}"),
        }
    }

    fn valu(&mut self, name: &str, src: &[Operand], dst: Option<&Operand>) {
        let at = |i: usize| self.read(&src[i]) as u32;
        let float = |i: usize| f32::from_bits(at(i));
        let compared = match name {
            "v_cmp_ne_u32" => Some(at(0) != at(1)),
            "v_cmp_lg_f32" => Some(float(0) < float(1) || float(0) > float(1)),
            "v_cmp_nle_f32" => Some(!(float(0) <= float(1))),
            _ => None,
        };
        if let Some(holds) = compared {
            self.s[VCC] = holds.into();
            self.s[VCC + 1] = 0;
            return;
        }
        let value = match name {
            "v_mov_b32" => at(0),
            "v_cndmask_b32" => at(usize::from(self.s[VCC] & 1 != 0)),
            "v_mul_f32" => (float(0) * float(1)).to_bits(),
            _ => panic!("unexpected {name}"),
        };
        self.write(dst.unwrap(), value.into());
    }

    fn run(mut self, code: &[Instruction], k: &Cascades) -> Self {
        let mut pc = ENTRY;
        let mut descriptor = None;
        while pc != RETURN {
            let inst = code.iter().find(|i| i.offset == pc).expect("instruction at pc");
            let name = inst.name().unwrap();
            pc += 4 * inst.words.len();
            match inst.fields(true) {
                Fields::Sopp { .. } if name == "s_waitcnt" => {}
                Fields::Sopp { imm } if name == "s_branch" => {
                    pc = pc.wrapping_add_signed(4 * isize::from(imm as i16));
                }
                Fields::Sop { dst, src, .. } => self.sop(name, dst.as_ref(), &src),
                Fields::Smem {
                    data: Some(Operand::Scalar { code, .. }),
                    base,
                    offset,
                    ..
                } => match name {
                    "s_load_dwordx4" => {
                        assert_eq!((base, offset), (Operand::Scalar { code: 74, dwords: 2 }, 0x180));
                        descriptor = Some(code);
                    }
                    "s_buffer_load_dword" => {
                        assert_eq!(
                            Some(base),
                            descriptor.map(|code| Operand::Scalar { code, dwords: 4 })
                        );
                        self.s[code as usize] = k.constant(offset);
                    }
                    _ => panic!("unexpected {name}"),
                },
                Fields::Valu(valu) => {
                    assert!(
                        matches!(inst.encoding, Encoding::Vop1 | Encoding::Vop2 | Encoding::Vopc),
                        "{name}"
                    );
                    self.valu(name, &valu.src, valu.dst.as_ref());
                }
                fields => panic!("unexpected {name}: {fields:?}"),
            }
        }
        self
    }
}

fn culled_cascades(code: &[Instruction], k: &Cascades, title_flag: u32) -> u32 {
    (0..4)
        .map(|c| {
            let skips = Lane::entering(k, title_flag, c, 0.0).run(code, k).s[TITLE_FLAG] & 1;
            (skips ^ 1) << c
        })
        .sum()
}

#[test]
fn each_cascade_is_culled_by_its_own_overflow_ratio() {
    let code = patched();
    for (ratios, mask) in [
        ([1.400_01, 1.0, 1.0, 1.0], 0xe),
        ([1.399_83, 1.0, 1.0, 1.0], 0xf),
        ([1.5, 1.5, 1.5, 1.5], 0x0),
        ([1.0, 1.5, 1.0, 1.0], 0xd),
        ([1.0, 1.0, 1.5, 1.0], 0xb),
        ([1.5, 1.5, 1.0, 1.0], 0xc),
        ([1.5, 1.5, 1.5, 1.0], 0x8),
        ([1.0, 1.0, 1.0, 1.0], 0xf),
    ] {
        let k = Cascades::from_ratios(ratios);
        assert_eq!(k.mask(), mask, "{ratios:?}");
        assert_eq!(culled_cascades(&code, &k, k.title_flag()), mask, "{ratios:?}");
    }
}

#[test]
fn no_cascade_is_culled_past_its_own_budget() {
    let code = patched();
    let (mut refined, mut handed_back) = (0, 0);
    let radii = [0.3f32, 1.057, 1.0572, 4.22, 4.24, 12.6, 12.8, 17.7, 17.8, 60.0];
    for i in 0..radii.len().pow(4) {
        let k = Cascades::from_radii(std::array::from_fn(|c| {
            radii[i / radii.len().pow(c as u32) % radii.len()]
        }));
        let culled = culled_cascades(&code, &k, k.title_flag());
        let outermost_fits = k.raw[3] < LIMITS[3];
        let expected = if k.title_flag() == 1 || outermost_fits { k.mask() } else { 0 };
        assert_eq!(culled, expected, "{k:?}");
        refined += u32::from(k.title_flag() == 0 && culled != 0);
        handed_back += u32::from(k.title_flag() == 0 && !outermost_fits);
    }
    assert!(refined > 0 && handed_back > 0, "{refined} {handed_back}");
}

#[test]
fn title_flag_override_and_unrelated_registers_are_preserved() {
    let code = patched();
    for ratios in [[1.0; 4], [1.5; 4], [1.0, 1.5, 1.0, 1.5]] {
        assert_eq!(culled_cascades(&code, &Cascades::from_ratios(ratios), 1), 0xf, "{ratios:?}");
    }
    let k = Cascades::from_radii([1.05, 8.0, 40.0, 180.0]);
    for (edge_blend, blends) in [(0.0, 0), (-0.0, 0), (0.25, 1), (f32::NAN, 0)] {
        for cascade in 0..4 {
            let before = Lane::entering(&k, 0, cascade, edge_blend);
            let after = before.clone().run(&code, &k);
            assert_eq!(after.s[VCC], blends, "{edge_blend}");
            for i in (0..128).filter(|i| !matches!(i, 12 | 13 | 96..=102 | 106 | 107)) {
                assert_eq!(after.s[i], before.s[i], "s{i}");
            }
            for i in (0..64).filter(|i| !matches!(i, 29 | 38)) {
                assert_eq!(after.v[i], before.v[i], "v{i}");
            }
        }
    }
}
