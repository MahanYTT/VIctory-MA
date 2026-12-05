//! Switches of the rewrites that make translated shaders cheaper on any
//! host (the `VICTORY_RDNA_FLOAT` rewrites of [`super::rdna`] are the ones
//! that apply only on the console's own kind of hardware). Each rewrite is exact (the program stores the same bits
//! with it as without) and on unless its switch is `0`; every switch is read
//! by the translation, so each is part of the shader cache translation key
//! (`build.rs` lists the `VICTORY_*` names in this crate's source).
//!
//! | Switch | Rewrite |
//! |--------|---------|
//! | `VICTORY_MINMAX_NONZERO` | the test for two zeros in a maximum or minimum is left out where one operand is a constant that is not zero |
//! | `VICTORY_MED3_CLAMP` | the median of a value and two constants is a clamp |
//! | `VICTORY_LEGACY_MIN` (off unless `1`) | only reached on AMD RDNA hosts (`host_rdna() & LEGACY`, or `VICTORY_HOST_RDNA=1`): the legacy multiply tests `min(|a|, |b|) == 0` for every factor pair, the form Mesa folds into one `v_mul_dx9_zero_f32`, and the zero is +0. Off: one factor known finite is tested alone, and the product of a zero and a finite value may be -0 |
//!
//! Rewrites that would leave out denormal flushes of values that cannot be
//! denormals are not here: the float lowering does not flush denormals
//! (`lower/minmax.rs`), so there is nothing for them to leave out.

use std::sync::OnceLock;

/// One rewrite of this module's table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rewrite {
    MinMaxNonzero = 1,
    Med3Clamp = 2,
    /// The legacy multiply's zero test is `min(|a|, |b|) == 0` for every pair (see
    /// `Lower::legacy_mul`); off, the test of the one known finite factor alone. Off by
    /// default (`VICTORY_LEGACY_MIN=1` on): the output differs from the other form, so it is
    /// part of the fingerprint like every switch here. From lobomfz/VIctory-xmem PR #257
    /// (Jojonobody2).
    LegacyMin = 4,
}

/// Every rewrite.
#[cfg(test)]
pub(crate) const ALL: u32 = 7;

/// The switches, by rewrite.
const SWITCHES: [(Rewrite, &str); 3] = [
    (Rewrite::MinMaxNonzero, "VICTORY_MINMAX_NONZERO"),
    (Rewrite::Med3Clamp, "VICTORY_MED3_CLAMP"),
    (Rewrite::LegacyMin, "VICTORY_LEGACY_MIN"),
];

/// The rewrites off unless their switch is `1` (the others are on unless `0`).
const OFF_BY_DEFAULT: u32 = Rewrite::LegacyMin as u32;

/// The rewrites on, as a set of [`Rewrite`] bits, by the environment.
fn from_environment() -> u32 {
    from_values(|name| std::env::var_os(name))
}

/// [`from_environment`] of the values `get` gives. Pure, for testing.
fn from_values(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> u32 {
    SWITCHES
        .iter()
        .filter(|(r, name)| {
            let v = get(name);
            if OFF_BY_DEFAULT & *r as u32 != 0 { v.is_some_and(|v| v == "1") } else { v.is_none_or(|v| v != "0") }
        })
        .fold(0, |set, (r, _)| set | *r as u32)
}

/// What the legacy multiply's zero test looks at (`Lower::legacy_mul`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ZeroTest {
    /// The first factor alone (it is known finite).
    A,
    /// The second factor alone.
    B,
    /// `min(|a|, |b|)`.
    Min,
}

/// The zero test for factors of which `fa`, `fb` are known finite; `min_on`:
/// [`Rewrite::LegacyMin`]. Off: a known finite factor is tested alone, else the min form.
pub(crate) fn legacy_zero_test(fa: bool, fb: bool, min_on: bool) -> ZeroTest {
    match (fa, fb) {
        (true, _) if !min_on => ZeroTest::A,
        (_, true) if !min_on => ZeroTest::B,
        _ => ZeroTest::Min,
    }
}

/// Whether `r` is on.
pub(crate) fn on(r: Rewrite) -> bool {
    #[cfg(test)]
    if let Some(set) = FOR_TEST.get() {
        return set & r as u32 != 0;
    }
    static SET: OnceLock<u32> = OnceLock::new();
    *SET.get_or_init(from_environment) & r as u32 != 0
}

#[cfg(test)]
thread_local! {
    /// Tests only: the rewrites on for this thread.
    static FOR_TEST: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// Tests only: runs `f` with exactly the rewrites in `set` on, on this
/// thread (a translation runs on the thread that asks for it).
#[cfg(test)]
pub(crate) fn with<R>(set: u32, f: impl FnOnce() -> R) -> R {
    let old = FOR_TEST.replace(Some(set));
    let r = f();
    FOR_TEST.set(old);
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each switch is among the `VICTORY_*` names `build.rs` finds, so its
    /// value joins the translation fingerprint and the shader cache's key.
    #[test]
    fn every_rewrite_has_a_switch_in_the_fingerprint() {
        for (r, name) in SWITCHES {
            assert!(
                env!("VICTORY_SHADER_SWITCHES").split(',').any(|n| n == name),
                "{r:?}: {name}"
            );
        }
        let all = SWITCHES.iter().fold(0, |s, (r, _)| s | *r as u32);
        assert_eq!(all, ALL);
    }

    #[test]
    fn the_rewrites_are_on_unless_a_switch_says_0() {
        // (the tests run without the switches set)
        assert_eq!(from_environment(), ALL & !OFF_BY_DEFAULT);
        let one = |name: &str| (name == "VICTORY_LEGACY_MIN").then(|| std::ffi::OsString::from("1"));
        assert_eq!(from_values(one), ALL);
        let zero = |name: &str| (name == "VICTORY_LEGACY_MIN").then(|| std::ffi::OsString::from("0"));
        assert_eq!(from_values(zero), ALL & !OFF_BY_DEFAULT);
        with(Rewrite::Med3Clamp as u32, || {
            assert!(on(Rewrite::Med3Clamp));
            assert!(!on(Rewrite::MinMaxNonzero));
        });
        with(0, || assert!(!on(Rewrite::Med3Clamp)));
        with(ALL, || assert!(on(Rewrite::MinMaxNonzero)));
    }

    /// The host's legacy product `min(|a|, |b|) == 0 ? 0 : a * b` (DXIL `FMin` returns the
    /// other operand when one is NaN, as `f32::min` does) is the console's: `+0` where a
    /// factor is ±0 (the other an infinity or NaN too), the IEEE product elsewhere.
    #[test]
    fn legacy_min_form_is_the_legacy_product() {
        let host = |a: f32, b: f32| if a.abs().min(b.abs()) == 0.0 { 0.0 } else { a * b };
        let want = |a: f32, b: f32| if a == 0.0 || b == 0.0 { 0.0 } else { a * b };
        let denormal = f32::from_bits(1);
        let big_denormal = f32::from_bits(0x007F_FFFF);
        let values = [
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.5,
            -3.25,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
            -f32::NAN,
            denormal,
            -denormal,
            big_denormal,
            -big_denormal,
            f32::MIN_POSITIVE,
            f32::MAX,
            -f32::MAX,
            1.0e-30,
            -1.0e-30,
        ];
        for a in values {
            for b in values {
                let (h, w) = (host(a, b), want(a, b));
                assert!(
                    h.to_bits() == w.to_bits() || h.is_nan() && w.is_nan(),
                    "a {:#010x} b {:#010x}: {h} vs {w}",
                    a.to_bits(),
                    b.to_bits()
                );
                if a == 0.0 || b == 0.0 {
                    assert_eq!(h.to_bits(), 0, "a zero factor gives +0");
                }
            }
        }
    }

    /// Off (the default) the zero test is the finite factor alone, the min form only where
    /// neither is known finite; on, always the min form.
    /// (Tests the choice `Lower::legacy_mul` makes, not the emitted module.)
    #[test]
    fn legacy_min_off_keeps_the_one_factor_test() {
        assert_eq!(legacy_zero_test(true, false, false), ZeroTest::A);
        assert_eq!(legacy_zero_test(true, true, false), ZeroTest::A);
        assert_eq!(legacy_zero_test(false, true, false), ZeroTest::B);
        assert_eq!(legacy_zero_test(false, false, false), ZeroTest::Min);
        for (fa, fb) in [(true, false), (false, true), (true, true), (false, false)] {
            assert_eq!(legacy_zero_test(fa, fb, true), ZeroTest::Min);
        }
        assert!(!on(Rewrite::LegacyMin), "off by default");
        with(Rewrite::LegacyMin as u32, || assert!(on(Rewrite::LegacyMin)));
    }
}