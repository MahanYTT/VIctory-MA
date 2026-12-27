// SPDX-License-Identifier: GPL-3.0-or-later
//! Use the production offline writer and both readers without Windows, a driver or game files.
#![allow(dead_code)]
#[path = "../../../crates/victory-native-pc/src/render/bindings.rs"]
mod bindings;
#[path = "../../../crates/victory-native-pc/src/render/stage.rs"]
mod desc;
#[path = "../../../crates/victory-native-pc/src/render/pack/index.rs"]
mod index;
#[path = "../../../crates/victory-native-pc/src/render/plan.rs"]
mod plan;
#[path = "../../../../crates/victory-gpu/src/packmake/writer.rs"]
mod writer;

use super::pack;
use bindings::Bindings;
use bindings::tests::{Data, PIXEL, VERTEX};
use desc::Stage;

fn fixture() -> Vec<u8> {
    let mut index = writer::Writer::new(3);
    let mut payload = Vec::new();
    for (stage, form, data) in [
        (2, 2, Vec::new()),
        (2, 0, Data::of(PIXEL).written()),
        (1, 0, Data::of(VERTEX).written()),
    ] {
        let code = pack::tests::code(&[stage, form]);
        let check = blake3::hash(&code).as_bytes()[..8].try_into().unwrap();
        index.add(
            (7, stage, form),
            [0; 16],
            check,
            data.len() as u32,
            code.len() as u32,
        );
        payload.extend(data);
        payload.extend(code);
    }
    index.list.extend(payload);
    index.list
}

#[test]
fn offline_writer_and_readers_agree_on_stages_and_joined_forms() {
    let bytes = fixture();
    let entries = index::index(&bytes).unwrap();
    assert_eq!(
        entries.iter().map(|e| e.key()).collect::<Vec<_>>(),
        [
            (7, Stage::Vertex, 0),
            (7, Stage::Pixel, 0),
            (7, Stage::Pixel, 2)
        ]
    );
    for entry in &entries[..2] {
        let binding = &bytes[entry.at..entry.at + entry.bindings];
        assert_eq!(Bindings::read(binding).unwrap().stage, entry.stage);
    }
    assert_eq!(entries[2].bindings, 0);
    let dir = pack::tests::folder("compat");
    let file = dir.join("render.pack");
    std::fs::write(&file, &bytes).unwrap();
    super::check(&file, None).unwrap();
    let mut changed = bytes;
    changed[entries[0].at] ^= 0xff;
    assert!(Bindings::read(&changed[entries[0].at..entries[0].at + entries[0].bindings]).is_err());
    *changed.last_mut().unwrap() ^= 1;
    std::fs::write(&file, changed).unwrap();
    assert!(super::check(&file, None).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn invalid_offsets_counts_keys_and_stages_are_rejected() {
    let dir = pack::tests::folder("bad-index");
    let file = dir.join("render.pack");
    let bytes = fixture();
    let mut invalid = vec![
        vec![],
        bytes[..37].to_vec(),
        bytes[..bytes.len() - 1].to_vec(),
    ];
    for offset in [0, u64::MAX] {
        let mut bad = bytes.clone();
        bad[32..40].copy_from_slice(&offset.to_le_bytes());
        invalid.push(bad);
    }
    let mut bad = bytes.clone();
    bad[24] = 99;
    invalid.push(bad);
    let mut bad = bytes;
    bad[25] = 0;
    invalid.push(bad);
    for bad in invalid {
        assert!(index::index(&bad).is_err());
        std::fs::write(&file, bad).unwrap();
        assert!(super::check(&file, None).is_err());
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn required_programs_and_truncated_pipeline_lists_fail_closed() {
    let dir = pack::tests::folder("pipelines-required");
    let file = dir.join("render.pack");
    let list = dir.join("render.pipelines");
    std::fs::write(&file, fixture()).unwrap();
    let required = |hash: u64| {
        let mut data = vec![1, 1];
        data.extend(hash.to_le_bytes());
        data.push(0);
        super::pipelines::write(&list, &[data]).unwrap();
    };
    required(7);
    super::check(&file, Some(&list)).unwrap();
    required(99);
    assert!(super::check(&file, Some(&list)).is_err());
    std::fs::write(&list, b"VICPSOS1\x01").unwrap();
    assert!(super::check(&file, Some(&list)).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

#[path = "../../shadermaker/src/candidates.rs"]
mod candidates;
#[path = "../../../crates/victory-native-pc/src/render/required.rs"]
mod required;
#[path = "../../../crates/victory-native-pc/src/render/fast.rs"]
mod fast;
