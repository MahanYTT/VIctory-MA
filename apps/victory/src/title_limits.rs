//! Limits the title built for the console's frame and never checks, which a
//! PC's settings, mods and frame rates reach (retail Series X|S 1.0.2.1).
//!
//! - **Doors in sight** (`VICTORY_MANY_DOORS`). For each picture the title goes
//!   through the doors and windows it sees, of which its table has room for some
//!   350, and counts them in a byte: with more than 255 in sight the count is
//!   back at 0 before it reaches the last, and the loop has no end. The thread
//!   never comes back and the picture stands still for good. Here it counts in
//!   the whole register, which the title clears and keeps whole anyway.
//! - **What a frame gives back** (`VICTORY_RETURN_LISTS`). What a frame no longer
//!   draws is written into one of two lists, one for the draws' records and one
//!   for those of the title's other pools, and handed back two frames later. Each
//!   has room for 40,000 a frame and nothing looks whether it is full: a frame
//!   that lets go of more (a change of place, a quarter that goes at once) writes
//!   over the other list and then over the counts themselves. Here both lie in
//!   memory of ours with room for 262,144 a frame.
//! - **An asset that is taken apart** (`VICTORY_ASSET_STOP`). The title stops
//!   itself (`int3`) first thing when the last user of one kind of asset lets go
//!   of it, although all that has to be put away then is written right behind the
//!   stop. It goes on to that.
//!
//! None of them does anything another way below the title's own limit. All are
//! on by default; `0` leaves the title's code. (From GPL-3.0-or-later ports; each
//! place was read again in the image.)

use crate::patch_util::{env_enabled_by_default, is_retail_1021, matches_fnv64};

type Known = (usize, usize, u64);

/// The count's register as it is read from the table's size on, cleared, and put
/// aside: whole each time.
const DOORS_AROUND: [Known; 3] = [
    (0x4d_b3bc, 7, 0x9d57_922f_8fe7_510a),
    (0x4d_b448, 3, 0xd828_a319_8d5a_33af),
    (0x4d_b549, 5, 0x6827_31dc_27da_a092),
];
/// Where the loop takes the byte, and what stands there instead.
const DOORS: [(Known, &[u8]); 2] = [
    // movzx eax, r14b -> mov eax, r14d; nop
    ((0x4d_b4e2, 4, 0x5b9e_fb8c_a6f5_17c1), &[0x44, 0x89, 0xf0, 0x90]),
    // inc r14b; movzx eax, r14b -> inc r14d; mov eax, r14d; nop
    ((0x4d_bd4e, 7, 0xa448_9b14_e956_f2f0), &[0x41, 0xff, 0xc6, 0x44, 0x89, 0xf0, 0x90]),
];

/// Entries a frame's part of a list has room for: the title's, and here.
const BUILT: usize = 40_000;
const ROOM: usize = 1 << 18;

/// The bytes of a frame's part: two words, then the entries.
const fn part(entries: usize) -> usize {
    8 + 4 * entries
}

/// One of the two lists: where the title has it, the instructions that say so
/// (`lea reg, [rip+x]`, by their first three bytes), and those that go to a
/// frame's part of it (`imul reg, reg, x`).
struct List {
    title: usize,
    leas: [(usize, [u8; 3]); 2],
    parts: [(usize, [u8; 3]); 2],
}

const LISTS: [List; 2] = [
    List {
        title: 0x8f2_3d30,
        leas: [(0xb_44b5, [0x4c, 0x8d, 0x0d]), (0x524_4dc6, [0x48, 0x8d, 0x3d])],
        parts: [(0xb_44d3, [0x4d, 0x69, 0xc0]), (0x524_4de6, [0x48, 0x69, 0xc0])],
    },
    List {
        title: 0x8f7_1f50,
        leas: [(0xb_4485, [0x4c, 0x8d, 0x05]), (0x524_4ea3, [0x48, 0x8d, 0x35])],
        parts: [(0xb_449a, [0x48, 0x69, 0xd2]), (0x524_4ebd, [0x48, 0x69, 0xc0])],
    },
];

/// The function that puts such an asset away, and the stop in it.
const PUTS_AWAY: Known = (0x3ed_2610, 133, 0xbe39_3462_0276_1ad0);
const STOP: usize = 0x3ed_2615;

/// Bytes at a place of the mapped image, and what goes there.
struct Change {
    at: usize,
    old: Vec<u8>,
    new: Vec<u8>,
}

/// Puts them in place. Whatever is not the code known here stays as it is.
///
/// # Safety
/// `base..base + size` is the mapped title image for `hash`, and none of its
/// code runs yet.
pub unsafe fn install(hash: &str, base: usize, size: usize) {
    if !is_retail_1021(hash) {
        return;
    }
    // SAFETY: bounds are checked, and the image is mapped and idle, by contract.
    let known = |&(at, len, fnv): &Known| unsafe { matches_fnv64(base, size, at, len, fnv) };
    let doors = || {
        let all = DOORS_AROUND.iter().chain(DOORS.iter().map(|(at, _)| at)).all(known);
        all.then(|| {
            let change = |&((at, len, _), new): &(Known, &[u8])| {
                // SAFETY: `known` found the bytes there.
                let old = unsafe { std::slice::from_raw_parts((base + at) as *const u8, len) }.to_vec();
                Change { at: base + at, old, new: new.to_vec() }
            };
            DOORS.iter().map(change).collect()
        })
    };
    let lists = || {
        let ours = victory_loader::near_data(base + LISTS[0].title, 4 * part(ROOM)).ok()?;
        list_changes(base, ours)
    };
    let asset = || known(&PUTS_AWAY).then(|| vec![Change { at: base + STOP, old: vec![0xcc], new: vec![0x90] }]);
    let limits: [(&str, &str, &dyn Fn() -> Option<Vec<Change>>); 3] = [
        ("doors in sight are counted past 255", "VICTORY_MANY_DOORS", &doors),
        ("room for 262144 returns a frame", "VICTORY_RETURN_LISTS", &lists),
        ("an asset is put away without a stop", "VICTORY_ASSET_STOP", &asset),
    ];
    for (what, switch, changes) in limits {
        if !env_enabled_by_default(switch) {
            continue;
        }
        let Some(changes) = changes() else {
            tracing::warn!("title limits: another code, left as it is: {what} ({switch})");
            continue;
        };
        // SAFETY: whole instructions of the idle image, replaced by whole ones
        // that do the same below the title's limit.
        match unsafe { write_all(&changes) } {
            Ok(()) => tracing::info!("title limits: {what} ({switch})"),
            Err(why) => tracing::warn!(%why, "title limits: left as it is: {what} ({switch})"),
        }
    }
}

/// All of `changes` or none: a list whose readers and writers are aimed at two
/// places would be worse than one that can overflow.
///
/// # Safety
/// As [`victory_loader::patch`] asks, for each.
unsafe fn write_all(changes: &[Change]) -> Result<(), String> {
    for (n, change) in changes.iter().enumerate() {
        // SAFETY: by contract.
        if let Err(e) = unsafe { victory_loader::patch(change.at, &change.old, &change.new) } {
            for done in &changes[..n] {
                // SAFETY: written a moment ago, and put back as it was.
                let _ = unsafe { victory_loader::patch(done.at, &done.new, &done.old) };
            }
            return Err(e.to_string());
        }
    }
    Ok(())
}

/// The instructions that lead to both lists, for the image at `base` and lists
/// of ours at `ours`; `None` where that is out of an instruction's reach.
fn list_changes(base: usize, ours: usize) -> Option<Vec<Change>> {
    const LONG: usize = 7;
    let instruction = |begins: [u8; 3], number: i32| {
        let mut all = begins.to_vec();
        all.extend_from_slice(&number.to_le_bytes());
        all
    };
    let lea = |at: usize, begins, to: usize| {
        i32::try_from(to as i64 - (at + LONG) as i64).ok().map(|away| instruction(begins, away))
    };
    let mut changes = Vec::new();
    for (list, ours) in LISTS.iter().zip([ours, ours + 2 * part(ROOM)]) {
        for (at, begins) in list.leas {
            let at = base + at;
            changes.push(Change { at, old: lea(at, begins, base + list.title)?, new: lea(at, begins, ours)? });
        }
        for (at, begins) in list.parts {
            let to = |entries| instruction(begins, part(entries) as i32);
            changes.push(Change { at: base + at, old: to(BUILT), new: to(ROOM) });
        }
    }
    Some(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patch_util::fnv64;
    use iced_x86::{Decoder, DecoderOptions, Mnemonic, Register};

    fn one(code: &[u8], at: usize) -> iced_x86::Instruction {
        Decoder::with_ip(64, code, at as u64, DecoderOptions::NONE).decode()
    }

    #[test]
    fn the_door_loop_counts_in_the_whole_register() {
        for ((at, len, _), new) in DOORS {
            assert_eq!(new.len(), len, "{at:#x}");
        }
        let taken = one(DOORS[0].1, 0);
        assert_eq!((taken.mnemonic(), taken.op0_register(), taken.op1_register()), (Mnemonic::Mov, Register::EAX, Register::R14D));
        let next: Vec<_> = Decoder::new(64, DOORS[1].1, DecoderOptions::NONE).iter().collect();
        assert_eq!((next[0].mnemonic(), next[0].op0_register()), (Mnemonic::Inc, Register::R14D));
        assert_eq!((next[1].mnemonic(), next[1].op0_register(), next[1].op1_register()), (Mnemonic::Mov, Register::EAX, Register::R14D));
    }

    #[test]
    fn both_lists_lead_to_ours_and_keep_their_registers() {
        let (base, ours) = (0x1_4000_0000, 0x1_5000_0000);
        let changes = list_changes(base, ours).unwrap();
        assert_eq!(changes.len(), 8);
        for (n, change) in changes.iter().enumerate() {
            let (old, new) = (one(&change.old, change.at), one(&change.new, change.at));
            assert!(old.len() == 7 && new.len() == 7 && old.op0_register() == new.op0_register());
            match new.mnemonic() {
                Mnemonic::Lea => {
                    let home = ours + if n < 4 { 0 } else { 2 * part(ROOM) };
                    assert_eq!(new.ip_rel_memory_address(), home as u64);
                }
                Mnemonic::Imul => {
                    assert_eq!((old.immediate32to64(), new.immediate32to64()), (0x2_7108, part(ROOM) as i64));
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(list_changes(0, 1 << 40).is_none(), "out of reach");
        // The title's first list, two frames of it, ends at the counts before the second.
        assert_eq!(LISTS[0].title + 2 * part(BUILT) + 0x10, LISTS[1].title);
    }

    /// Reads the player's own copy, so it runs only where one is named.
    #[test]
    fn every_place_is_in_the_title() {
        let Some(exe) = std::env::var_os("VICTORY_TEST_TITLE") else { return };
        let file = std::fs::read(exe).expect("the title named by VICTORY_TEST_TITLE");
        let title = victory_loader::prepare_owned(file).expect("a title");
        let there = |at: usize, len: usize| {
            let from = title.info.rva_to_file_offset(at as u32).expect("in a section") as usize;
            &title.bytes[from..from + len]
        };
        for (at, len, fnv) in DOORS_AROUND.into_iter().chain(DOORS.map(|(at, _)| at)).chain([PUTS_AWAY]) {
            assert_eq!(fnv64(there(at, len)), fnv, "{at:#x}");
        }
        assert_eq!(there(STOP, 1), [0xcc]);
        for change in list_changes(0, 0x1000_0000).unwrap() {
            assert_eq!(there(change.at, change.old.len()), change.old, "{:#x}", change.at);
        }
    }
}
