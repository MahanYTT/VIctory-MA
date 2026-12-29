// The entries of the sun soft-shadow per-lane cascade early-cull check in by_hash::CODE.
// Program 9991e29feaa26e3e (len 11072, fnv 0xc76d_ec7e_ee91_9276): when a single
// cascade's filter radius exceeds its limit, the title clears scalar s12 and disables
// early culling across the whole screen. Evaluate each lane's own cascade instead:
// cull(c) = s12 || (clamped[3] < 8 && scale[c] * clamped[3] <= 1.4 * scale[3] * clamped[c]).
// Scratch registers: s96..s99 CBV descriptor, s100 scale[0] / cap mask, s101 scale[2],
// s102 clamped[3], v29 scale[c], v38 clamped[c]. The body lives in the trailing padding.
(
    &[
        0xBF8C_C07F, // 1864 s_waitcnt lgkmcnt(0)
        0xBF06_800C, // 1868 s_cmp_eq_u32 s12, 0
        0xBF82_0492, // 186c s_branch 0x2ab8
        0x7C0A_5A80, // 1870 v_cmp_lg_f32 vcc, 0, v45
    ],
    &[
        0xF408_1825, 0xFA00_0180, 0x858C_807E, 0xBF8C_C07F,
        0xF420_1930, 0xFA00_0090, 0xF420_1970, 0xFA00_00B0,
        0xF420_19B0, 0xFA00_006C, 0xBF8C_C07F, 0x7E3A_0264,
        0x7E4C_0240, 0x7D8A_4A81, 0x023A_3A10, 0x024C_4C41,
        0x7D8A_4A82, 0x023A_3A65, 0x024C_4C42, 0x7D8A_4A83,
        0x023A_3A18, 0x024C_4C66, 0x103A_3A66, 0x104C_4C18,
        0x104C_4CFF, 0x3FB3_3333, 0x7C18_4D1D, 0xBF09_FF66,
        0x4100_0000, 0x85E4_807E, 0x88EA_646A, 0x878C_6A0C,
        0xBF82_FB4D,
    ],
)
