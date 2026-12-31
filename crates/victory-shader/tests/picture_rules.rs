//! The rules that put two things in the picture right: the overhead cables'
//! shadows in the sun (`emit/by_hash/code.rs`), and reflections that took the
//! colour of a ray nobody traced (`emit/by_hash/untraced_rays.rs`).
//!
//! Kept in `tests/`, not `src/`, so that a change here never changes
//! `victory_shader::sources()` and with it the key of every kept translation.

use victory_shader::gfx10;

/// `by_hash::Code`, for the table's text.
#[allow(dead_code)]
struct Code {
    len: usize,
    fnv: u64,
    from: usize,
    to: usize,
    words: &'static [u32],
    every_host: bool,
}
const DEFRAG_SCAN: &[u32] = include!("../src/emit/by_hash/defrag_scan.rs");
const SUN_CULL: (&[u32], &[u32]) = include!("../src/emit/by_hash/sun_cull.rs");
const CODE: &[Code] = include!("../src/emit/by_hash/code.rs");
const UNTRACED_RAYS: &[(u64, usize)] = include!("../src/emit/by_hash/untraced_rays.rs");

/// The programs that draw cables into the sun's maps, and the two words of the
/// title's `v_min_f32 radius, 0.02, radius` in each.
const CABLES: [(usize, u64, [u32; 2]); 3] = [
    (1856, 0xb123_78ff_e9f0_4728, [0x1E0A_0AFF, 0x3CA3_D70A]),
    (3648, 0x3387_be80_88dd_650d, [0x1E1E_08FF, 0x3CA3_D70A]),
    (3648, 0x29ee_ed3d_a617_c470, [0x1E1E_08FF, 0x3CA3_D70A]),
];

fn text(words: [u32; 2]) -> String {
    // (The decoder reads up to an `s_endpgm`.)
    let code: Vec<u8> = words.iter().chain(&[0xBF81_0000]).flat_map(|w| w.to_le_bytes()).collect();
    gfx10::decode(&code).unwrap()[0].text(true)
}

#[test]
fn a_cable_is_held_to_three_centimetres_at_least_in_the_same_registers() {
    assert!(!DEFRAG_SCAN.is_empty() && !SUN_CULL.0.is_empty());
    for (len, fnv, title) in CABLES {
        let rules: Vec<_> = CODE.iter().filter(|r| (r.len, r.fnv) == (len, fnv)).collect();
        let [rule] = rules[..] else { panic!("{} rules for {fnv:016x}", rules.len()) };
        assert!(rule.every_host && rule.to == rule.from + 8 && rule.to <= rule.len);
        let ours: [u32; 2] = rule.words.try_into().unwrap();
        let (title, ours_text) = (text(title), text(ours));
        assert!(title.contains("v_min_f32") && ours_text.contains("v_max_f32"), "{title}: {ours_text}");
        assert_eq!(title.split_whitespace().last(), ours_text.split_whitespace().last());
        assert_eq!(f32::from_bits(ours[1]), 0.03);
    }
}

#[test]
fn each_reflection_program_has_one_compare_and_each_is_an_instructions_place() {
    for (i, &(program, at)) in UNTRACED_RAYS.iter().enumerate() {
        assert!(!UNTRACED_RAYS[..i].iter().any(|e| e.0 == program), "{program:016x} twice");
        assert_eq!(at % 4, 0, "{program:016x}");
    }
}
