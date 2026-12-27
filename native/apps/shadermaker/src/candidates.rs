// SPDX-License-Identifier: GPL-3.0-or-later
//! The supported build also contains unused stages and untranslatable
//! containers (PC_RENDER.md, "A pack from your own game"). Report those
//! separately from a missing dependency of a recorded pipeline.
use std::collections::BTreeMap;

pub(super) fn skipped(counts: &BTreeMap<String, usize>) -> usize {
    ["not translated", "of a stage no pack has"]
        .iter()
        .filter_map(|key| counts.get(*key))
        .sum()
}

#[test]
fn mixed_batch_preserves_usable_shaders_and_reports_skips() {
    let counts = BTreeMap::from([
        ("pixel".into(), 4),
        ("not translated".into(), 2),
        ("of a stage no pack has".into(), 1),
    ]);
    assert_eq!(skipped(&counts), 3);
    assert_eq!(skipped(&BTreeMap::new()), 0);
}

pub(super) type Required = std::collections::BTreeSet<(u64, u64, bool)>;

pub(super) fn required(built_in: &str, drawn: &[u8]) -> Result<Required, String> {
    let mut pairs = Required::new();
    for line in built_in.lines().filter(|l| !l.trim().is_empty()) {
        let (mesh, pixel) = line.trim().split_once(' ').ok_or("Invalid built-in pair")?;
        let key = |s| u64::from_str_radix(s, 16).map_err(|_| "Invalid built-in hash");
        for quad in [false, true] {
            pairs.insert((key(mesh)?, key(pixel.trim())?, quad));
        }
    }
    super::required::visit(drawn, |keys, quad| {
        let (mut mesh, mut pixel) = (None, None);
        for key in keys.chunks_exact(9) {
            let hash = u64::from_le_bytes(key[1..].try_into().expect("eight bytes"));
            match key[0] {
                7 => mesh = Some(hash),
                1 => pixel = Some(hash),
                _ => {}
            }
        }
        if let Some((mesh, pixel)) = mesh.zip(pixel) {
            pairs.insert((mesh, pixel, quad));
        }
        Ok(())
    })?;
    Ok(pairs)
}

#[test]
fn speculative_pipeline_cannot_require_a_join_or_the_wrong_variant() {
    use super::required::{TAG, record};
    let mut pipeline = vec![2, 7];
    pipeline.extend(11u64.to_le_bytes());
    pipeline.push(1);
    pipeline.extend(22u64.to_le_bytes());
    pipeline.push(0);
    let mut created = b"VICPSOS1".to_vec();
    created.extend((pipeline.len() as u32).to_le_bytes());
    created.extend(&pipeline);
    let built_in = "aa bb";
    let base = required(built_in, &created).unwrap();
    assert_eq!(
        base,
        Required::from([(0xaa, 0xbb, false), (0xaa, 0xbb, true)])
    );
    let mut history = TAG.to_vec();
    history.extend(record(&pipeline, 1));
    let actual = required(built_in, &history).unwrap();
    assert!(actual.contains(&(11, 22, true)));
    assert!(!actual.contains(&(11, 22, false)));
    assert_eq!(required(include_str!("pairs.txt"), &[]).unwrap().len(), 170);
}
