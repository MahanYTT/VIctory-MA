// The entries of `by_hash::LOCAL_WAVE_BODY`: data only, read by the code there;
// not part of the translator's identity (`crate::sources`): each program's
// cache key takes what applies to it (`crate::emit::rules_for`).
//
// Shadow sampling body ranges that are wave-local on Wave32 hosts;
// uniform spills mirror into lanes 0 and 1 of each half while final reductions
// after the join still exchange across both halves.
&[
    (0x0a5ecfee6b79e13b, 0x1138, 0x7040), // CS_GenerateShadowMasks_HairOnly
    (0xbc76_c37f_9fa3_672b, 0x1108, 0x7010), // CS_GenerateShadowMasks
    (0x12b0_005a_30bc_18a9, 0x12a0, 0x6fb0), // CS_GenerateShadowMasks_Raytraced
]
