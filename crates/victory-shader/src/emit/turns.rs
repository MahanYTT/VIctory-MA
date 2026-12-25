//! Zero-`f64` double-single exact trigonometric turns (`VICTORY_EXACT_TRIG=1`).
//!
//! Computes `sin(2*pi*x)` and `cos(2*pi*x)` for RDNA2 `v_sin_f32` / `v_cos_f32`
//! using quadrant reduction onto `[0, 1/8]` and a compensated Horner Taylor
//! polynomial in pure `f32` (`dx.op.tertiary.f32` `FMad`, zero `f64` or `u64`
//! instructions), staying within 1 ULP of exact double precision across all
//! normal `f32` angles while preserving exact zeros, subnormal flush, and
//! infinity-to-NaN semantics.

use std::sync::OnceLock;

use super::{Bin, Lower, V, pred};

#[cfg(test)]
std::thread_local! {
    static FORCE_EXACT_TRIG: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether `VICTORY_EXACT_TRIG=1` is enabled for double-single zero-f64 trig lowering.
pub(super) fn exact_trig_enabled() -> bool {
    #[cfg(test)]
    if FORCE_EXACT_TRIG.with(|c| c.get()) {
        return true;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_EXACT_TRIG")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true"))
    })
}

fn ds_split(v: f64) -> (f32, f32) {
    let hi = v as f32;
    let lo = (v - f64::from(hi)) as f32;
    (hi, lo)
}

/// Taylor coefficients for `cos(2*pi*s)` and `sin(2*pi*s)/s` on `s in [0, 1/8]`,
/// split into double-single `(hi, lo)` pairs.
fn turns_ds_coeffs() -> ([(f32, f32); 7], [(f32, f32); 7]) {
    let tau = std::f64::consts::TAU;
    let mut fact = 1.0f64;
    let mut pow = 1.0f64;
    let mut cos_c = [(0.0f32, 0.0f32); 7];
    let mut sin_c = [(0.0f32, 0.0f32); 7];
    for k in 0..7 {
        let sign = if k % 2 == 0 { 1.0 } else { -1.0 };
        if k > 0 {
            fact *= (2 * k - 1) as f64 * (2 * k) as f64;
            pow *= tau * tau;
        }
        cos_c[k] = ds_split(sign * pow / fact);
        sin_c[k] = ds_split(sign * pow * tau / (fact * (2 * k + 1) as f64));
    }
    (cos_c, sin_c)
}

impl Lower<'_> {
    fn fneg(&mut self, v: V) -> V {
        let bits = self.as_int(v);
        let sign = self.s.m.i32(0x8000_0000);
        let flipped = self.s.m.bin(self.cur, Bin::Xor, bits, sign);
        self.as_float(flipped)
    }

    fn two_prod(&mut self, a: V, b: V) -> (V, V) {
        let c = self.cur;
        let p = self.s.m.bin(c, Bin::Mul, a, b);
        let np = self.fneg(p);
        let e = self.fmad(a, b, np);
        (p, e)
    }

    fn pick_f32(&mut self, cond: V, a: f32, b: f32) -> V {
        let ca = self.s.m.f32(a.to_bits());
        let cb = self.s.m.f32(b.to_bits());
        self.s.m.select(self.cur, cond, ca, cb)
    }

    /// Lowers `v_sin_f32` (`cosine == false`) or `v_cos_f32` (`cosine == true`)
    /// using quadrant reduction and zero-`f64` double-single compensated Horner.
    pub(super) fn trig_turns_exact(&mut self, angle: V, cosine: bool, no_zero_sign: bool) -> V {
        let c = self.cur;
        // Reduce angle into [-0.5, 0.5] turns via round-to-nearest-even (`dx.op.unary.f32(26)`).
        let whole = self.unary(26, angle);
        let turn = self.s.m.bin(c, Bin::Sub, angle, whole);
        let size = self.unary(6, turn); // FAbs

        let eighth = self.s.m.f32(0.125_f32.to_bits());
        let quarter = self.s.m.f32(0.25_f32.to_bits());
        let three_eighths = self.s.m.f32(0.375_f32.to_bits());
        let half_turn = self.s.m.f32(0.5_f32.to_bits());
        let fzero = self.s.m.f32(0);

        let near = self.s.m.cmp(c, pred::OLE, size, eighth);
        let lt_3_8 = self.s.m.cmp(c, pred::OLT, size, three_eighths);
        let true_bit = self.s.m.bool(true);
        let not_near = self.s.m.bin(c, Bin::Xor, near, true_bit);
        let middle = self.s.m.bin(c, Bin::And, not_near, lt_3_8);

        let left = self.s.m.bin(c, Bin::Sub, quarter, size);
        let left_size = self.unary(6, left);
        let rest = self.s.m.bin(c, Bin::Sub, half_turn, size);
        let n_mid = self.s.m.select(c, middle, left_size, rest);
        let n = self.s.m.select(c, near, size, n_mid);

        // On `middle` (1/8 < |turn| < 3/8), sin/cos swap identities.
        let use_cos = if cosine {
            self.s.m.bin(c, Bin::Xor, middle, true_bit)
        } else {
            middle
        };

        // Guard tiny angles (< 2^-27) against subnormal intermediates when squaring.
        let tiny_cut = self.s.m.f32(0x3200_0000); // 2^-27
        let scale_up = self.s.m.f32(0x5B80_0000); // 2^56
        let scale_dn = self.s.m.f32(0x2380_0000); // 2^-56
        let small = self.s.m.cmp(c, pred::OLT, n, tiny_cut);
        let n_up = self.s.m.bin(c, Bin::Mul, n, scale_up);
        let s_scaled = self.s.m.select(c, small, n_up, n);
        let u_arg = self.s.m.select(c, small, fzero, n);
        let u = self.two_prod(u_arg, u_arg);

        let (cos_c, sin_c) = turns_ds_coeffs();
        let mut q = self.pick_f32(use_cos, cos_c[6].0, sin_c[6].0);
        for k in (3..=5).rev() {
            let ck = self.pick_f32(use_cos, cos_c[k].0, sin_c[k].0);
            q = self.fmad(q, u.0, ck);
        }

        let mut error: Option<V> = None;
        for k in (0..=2).rev() {
            let hi = self.pick_f32(use_cos, cos_c[k].0, sin_c[k].0);
            let lo = self.pick_f32(use_cos, cos_c[k].1, sin_c[k].1);
            let sum = self.fmad(q, u.0, hi);
            let diff = self.s.m.bin(c, Bin::Sub, hi, sum);
            let residual = self.fmad(q, u.0, diff);
            let residual = self.fmad(q, u.1, residual);
            let local = self.s.m.bin(c, Bin::Add, residual, lo);
            error = Some(match error {
                Some(prev) => self.fmad(prev, u.0, local),
                None => local,
            });
            q = sum;
        }
        let error = error.expect("three compensated Horner steps");

        let cos_val = self.s.m.bin(c, Bin::Add, q, error);
        let (sp, sep) = self.two_prod(s_scaled, q);
        let slo = self.fmad(s_scaled, error, sep);
        let sin_raw = self.s.m.bin(c, Bin::Add, sp, slo);
        let sin_dn = self.s.m.bin(c, Bin::Mul, sin_raw, scale_dn);
        let sin_val = self.s.m.select(c, small, sin_dn, sin_raw);
        let v_raw = self.s.m.select(c, use_cos, cos_val, sin_val);

        // Flush subnormal f32 magnitudes to +0.0 (matching RDNA2 FTZ semantics).
        let v_bits = self.as_int(v_raw);
        let mag_mask = self.s.m.i32(0x7FFF_FFFF);
        let flt_min = self.s.m.i32(0x0080_0000);
        let v_mag = self.s.m.bin(c, Bin::And, v_bits, mag_mask);
        let v_sub = self.s.m.cmp(c, pred::IULT, v_mag, flt_min);
        let v = self.s.m.select(c, v_sub, fzero, v_raw);

        // Reconstruct quadrant sign.
        let v_set = self.s.m.cmp(c, pred::ONE, v, fzero);
        let neg_base = if cosine {
            let left_neg = self.s.m.cmp(c, pred::OLT, left, fzero);
            let not_middle = self.s.m.bin(c, Bin::Xor, middle, true_bit);
            let far = self.s.m.bin(c, Bin::And, not_near, not_middle);
            let cos_neg = self.s.m.select(c, middle, left_neg, far);
            let false_bit = self.s.m.bool(false);
            self.s.m.select(c, near, false_bit, cos_neg)
        } else {
            self.s.m.cmp(c, pred::OLT, turn, fzero)
        };
        let neg = self.s.m.bin(c, Bin::And, neg_base, v_set);
        let negated = self.fneg(v);
        let mut out = self.s.m.select(c, neg, negated, v);

        if !cosine && !no_zero_sign {
            let angle_zero = self.s.m.cmp(c, pred::OEQ, angle, fzero);
            out = self.s.m.select(c, angle_zero, angle, out);
        }

        // +/-Inf produces qNaN; NaN naturally propagates through the polynomial.
        let angle_bits = self.as_int(angle);
        let angle_mag = self.s.m.bin(c, Bin::And, angle_bits, mag_mask);
        let inf_bits = self.s.m.i32(0x7F80_0000);
        let is_inf = self.s.m.cmp(c, pred::EQ, angle_mag, inf_bits);
        let qnan = self.s.m.f32(0x7FC0_0000);
        self.s.m.select(c, is_inf, qnan, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pure-Rust f32 reference evaluating the identical compensated Horner formula
    /// to verify 1-ULP accuracy against `f64::sin`/`f64::cos` without requiring GPU hardware.
    fn eval_ds_turns(angle: f32, cosine: bool) -> f32 {
        if angle.is_infinite() || angle.is_nan() {
            return f32::NAN;
        }
        let whole = angle.round_ties_even();
        let turn = angle - whole;
        let size = turn.abs();
        let near = size <= 0.125;
        let middle = !near && size < 0.375;
        let left = 0.25 - size;
        let n = if near {
            size
        } else if middle {
            left.abs()
        } else {
            0.5 - size
        };
        let use_cos = if cosine { !middle } else { middle };
        let tiny_cut = f32::from_bits(0x3200_0000);
        let scale_up = f32::from_bits(0x5B80_0000);
        let scale_dn = f32::from_bits(0x2380_0000);
        let small = n < tiny_cut;
        let s_scaled = if small { n * scale_up } else { n };
        let u_arg = if small { 0.0 } else { n };
        let u0 = u_arg * u_arg;
        let u1 = u_arg.mul_add(u_arg, -u0);

        let (cos_c, sin_c) = turns_ds_coeffs();
        let pick = |k: usize| if use_cos { cos_c[k] } else { sin_c[k] };
        let mut q = pick(6).0;
        for k in (3..=5).rev() {
            q = q.mul_add(u0, pick(k).0);
        }
        let mut err = 0.0f32;
        for k in (0..=2).rev() {
            let (hi, lo) = pick(k);
            let sum = q.mul_add(u0, hi);
            let diff = hi - sum;
            let res = q.mul_add(u0, diff);
            let res = q.mul_add(u1, res);
            let local = res + lo;
            err = if k == 2 { local } else { err.mul_add(u0, local) };
            q = sum;
        }
        let v_raw = if use_cos {
            q + err
        } else {
            let sp = s_scaled * q;
            let sep = s_scaled.mul_add(q, -sp);
            let slo = s_scaled.mul_add(err, sep);
            let sin_raw = sp + slo;
            if small { sin_raw * scale_dn } else { sin_raw }
        };
        let v = if (v_raw.to_bits() & 0x7FFF_FFFF) < 0x0080_0000 {
            0.0
        } else {
            v_raw
        };
        let neg = if cosine {
            !near && if middle { left < 0.0 } else { true }
        } else {
            turn < 0.0
        };
        let mut out = if neg && v != 0.0 { -v } else { v };
        if !cosine && angle == 0.0 {
            out = angle;
        }
        out
    }

    #[test]
    fn double_single_turns_stays_within_one_ulp_of_f64_across_angles() {
        let samples = [
            0.0_f32, -0.0, 1e-12, -1e-12, 0.0625, 0.125, 0.25, 0.375, 0.5, -0.25, -0.5,
            0.1234567, 0.33333334, 0.7777778, 12.125, -99.375, 1024.0625, 65535.25,
        ];
        for &a in &samples {
            for cosine in [false, true] {
                let got = eval_ds_turns(a, cosine);
                let turn = f64::from(a) - f64::from(a.round_ties_even());
                let exact_zero = if cosine {
                    turn.abs() == 0.25
                } else {
                    turn == 0.0 || turn.abs() == 0.5
                };
                if exact_zero {
                    assert_eq!(got, 0.0, "angle={a} cosine={cosine}");
                    continue;
                }
                let exact = if cosine {
                    (turn * std::f64::consts::TAU).cos() as f32
                } else {
                    (turn * std::f64::consts::TAU).sin() as f32
                };
                let ulps = got.to_bits().abs_diff(exact.to_bits());
                assert!(
                    ulps <= 1,
                    "angle={a} cosine={cosine}: got={got} ({:#x}) exact={exact} ({:#x}) ulps={ulps}",
                    got.to_bits(),
                    exact.to_bits(),
                );
            }
        }
        assert!(eval_ds_turns(f32::INFINITY, false).is_nan());
        assert!(eval_ds_turns(f32::NEG_INFINITY, true).is_nan());
        assert_eq!(eval_ds_turns(-0.0, false).to_bits(), (-0.0_f32).to_bits());
    }

    #[test]
    fn exact_trig_dxil_lowers_and_validates_for_sin_and_cos() {
        use crate::native::{ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource};

        const S_ENDPGM: u32 = 0xBF81_0000;
        // s[4:5] = table ptr, s[16:19] = UAV desc, v1 = v_sin_f32(s1), v2 = v_cos_f32(s1),
        // v1 = v_add_f32(v1, v2), buffer_store_dword v1, v0, s[16:19]
        let words = [
            0xBE84_0300,
            0xBE85_0380,
            0xF408_0402,
            0xFA00_0000,
            0x7E02_6A01, // v_sin_f32_e32 v1, s1 (VOP1 op 0x35)
            0x7E04_6C01, // v_cos_f32_e32 v2, s1 (VOP1 op 0x36)
            0x0602_0501, // v_add_f32_e32 v1, v1, v2
            0xE070_1000,
            0x8004_0100, // buffer_store_dword v1, v0, s[16:19]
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
        FORCE_EXACT_TRIG.with(|f| f.set(true));
        let emitted = crate::emit::emit(&c, &native, &p, &st, &stage_io, &res);
        FORCE_EXACT_TRIG.with(|f| f.set(false));
        let mut shader = emitted.expect("exact trig shader must lower cleanly");
        assert!(!shader.dxil.is_empty());
        #[cfg(windows)]
        if let Ok(mut validator) = crate::emit::validator::Validator::load(
            crate::emit::validator::Validator::default_path().as_deref(),
        ) {
            validator.validate(&mut shader.dxil).expect("exact trig DXIL validation failed");
        }
    }
}
