//! Replacement programs whose non-opaque candidate walks hung NVIDIA GPUs (`0x887A0005` / `0x887A0006`)
//! trace every ray with opaque-only hardware traversal: no non-opaque triangle candidate comes back to the
//! program, so its candidate loop does not run. The two contact queries that already specify
//! `RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH | RAY_FLAG_CULL_NON_OPAQUE` (`0x84`) with an empty `Proceed()`
//! body preserve `0x84` so mutually exclusive DXR flags (`FORCE_OPAQUE` and `CULL_NON_OPAQUE`) are never combined.

const FORCED_OPAQUE: [&str; 25] = [
    "08e50a381bf0a55d",
    "0f9382de73901605",
    "0fa0a1fcb90a8d21",
    "17829ac71aab4e8d",
    "306e8053bb5c7b83",
    "3592426e3e9142d8",
    "36f04a4ed0ad1d9b",
    "381ef16494cc782d",
    "3adb6fc86da11a5b",
    "3d121c93c7f9a057",
    "41d9434155880e8a",
    "6d7fe7745ab9c6d8",
    "8e5d070d8d4793ea",
    "9ac4b1d124bf5473",
    "a1b20bc47e3c9597",
    "a74a0746279f960d",
    "aeb93e0888250bd3",
    "afeea48bbb9913ad",
    "b58eb3ca6ee46427",
    "be59cd593738e557",
    "ca91c1392fd098a4",
    "d5f6125b52723fc9",
    "e8c962358d862e3f",
    "f22a76fcb967ee59",
    "f76abe011ea678b3",
];

const HELPER: &str = "uint force_opaque(uint f) { return (f & ~2u) | 1u; }";

fn source(hash: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../shaders/replace")
        .join(format!("{hash}.compute.hlsl"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn listed_replacements_trace_only_opaque_geometry_with_valid_dxr_flags() {
    let mut preserved_cull_non_opaque = 0usize;
    for hash in FORCED_OPAQUE {
        let text = source(hash);
        assert!(text.contains(HELPER), "{hash}: no force_opaque helper");
        let mut queries = 0usize;
        for (at, open) in text.match_indices("RayQuery<") {
            let rest = &text[at + open.len()..];
            let flags = &rest[..rest.find('>').expect("RayQuery template closes")];
            let exclusivity = [
                flags.contains("RAY_FLAG_FORCE_OPAQUE"),
                flags.contains("RAY_FLAG_FORCE_NON_OPAQUE"),
                flags.contains("RAY_FLAG_CULL_OPAQUE"),
                flags.contains("RAY_FLAG_CULL_NON_OPAQUE"),
            ];
            let active_exclusive = exclusivity.into_iter().filter(|&b| b).count();
            assert_eq!(
                active_exclusive, 1,
                "{hash}: RayQuery<{flags}> must set exactly one of FORCE_OPAQUE or CULL_NON_OPAQUE (never FORCE_NON_OPAQUE/CULL_OPAQUE or mutually exclusive combinations)"
            );
            assert!(
                !flags.contains("RAY_FLAG_FORCE_NON_OPAQUE") && !flags.contains("RAY_FLAG_CULL_OPAQUE"),
                "{hash}: RayQuery<{flags}> walks non-opaque candidates or culls opaque geometry"
            );
            if flags.contains("RAY_FLAG_CULL_NON_OPAQUE") {
                assert!(
                    hash == "afeea48bbb9913ad" || hash == "e8c962358d862e3f",
                    "{hash}: unexpected CULL_NON_OPAQUE site"
                );
                preserved_cull_non_opaque += 1;
            } else {
                assert!(
                    flags.contains("RAY_FLAG_FORCE_OPAQUE"),
                    "{hash}: RayQuery<{flags}> missing RAY_FLAG_FORCE_OPAQUE"
                );
            }
            queries += 1;
        }
        let mut traces = 0usize;
        for (at, open) in text.match_indices(".TraceRayInline(") {
            let rest = &text[at + open.len()..];
            let flags = rest.split(',').nth(1).expect("TraceRayInline flags").trim();
            if flags.contains("RAY_FLAG_CULL_NON_OPAQUE") {
                assert!(
                    !flags.starts_with("force_opaque("),
                    "{hash}: CULL_NON_OPAQUE contact query must not combine FORCE_OPAQUE via force_opaque()"
                );
            } else {
                assert!(
                    flags.starts_with("force_opaque("),
                    "{hash}: TraceRayInline flags {flags} not forced opaque"
                );
            }
            traces += 1;
        }
        assert!(queries > 0 && traces == queries, "{hash}: query/trace count mismatch ({queries} vs {traces})");
    }
    assert_eq!(preserved_cull_non_opaque, 2, "expected the two 0x84 contact queries to preserve CULL_NON_OPAQUE");
}
