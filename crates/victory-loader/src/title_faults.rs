//! Places where the title's own code reads through nothing, or stops itself,
//! on a PC and not on the console (retail Series X|S 1.0.2.1). The exception
//! handler has the title go on there with an answer the title knows for "there
//! is none", instead of ending the session with a crash report.
//!
//! Why these fault here: most are a lookup whose result is tested by every
//! caller but one, or an object another thread takes away between the question
//! and the use. The console's threads keep other times, and its freed memory
//! keeps what it held. A PC has more and faster threads, runs above the 30
//! frames a second the title was timed for, and gives freed pages back.
//!
//! Why in the exception handler and not as patches, like
//! `apps/victory/src/stability.rs`: nothing runs before the fault itself, so a
//! session that never meets one of these pays nothing, and none of the title's
//! code is changed. What a detour does better (a race that corrupts instead of
//! faulting) stays a detour there; the two lists do not overlap.
//!
//! What keeps this from hiding a crash that is something else:
//! - The image is known by its whole hash ([`enable_title_faults`]), and the
//!   code at each place, both around the fault and where the title goes on, is
//!   compared when the guard is turned on (after our own patches: a place one
//!   of them changed is left out) and again at the fault (a mod may have
//!   changed it since).
//! - The kind of exception, the address read and the register that holds
//!   nothing must all be the ones of that place. Anything else stays a crash
//!   and is reported as one.
//! - A place that comes back without the title getting on ([`gets_on`]) is
//!   given up, so a loop ends as a crash report and not as a hang.
//!
//! `VICTORY_TITLE_FAULTS=0` turns all of it off, and a list of names in
//! `VICTORY_TITLE_FAULTS_SKIP` those places alone. The handler only counts:
//! it may run on a small stack with any lock held, so another thread says it
//! in the log ([`title_fault_news`]).
//!
//! The places were collected from the crash reports of several GPL-3.0-or-later
//! ports of this title; each was read again in the image before it was listed.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, EXCEPTION_BREAKPOINT};
use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, EXCEPTION_RECORD};

use crate::crash::diagnostic_read;

const TITLE_HASH: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

/// A register of the faulting thread.
#[derive(Clone, Copy)]
enum Reg {
    Rax,
    Rcx,
    Rdx,
    Rdi,
    R12,
}

impl Reg {
    fn of(self, ctx: &mut CONTEXT) -> &mut u64 {
        match self {
            Reg::Rax => &mut ctx.Rax,
            Reg::Rcx => &mut ctx.Rcx,
            Reg::Rdx => &mut ctx.Rdx,
            Reg::Rdi => &mut ctx.Rdi,
            Reg::R12 => &mut ctx.R12,
        }
    }
}

/// What is wrong at a place.
#[derive(Clone, Copy)]
enum Fault {
    /// A read at `field` behind `reg`, which holds one of `holds`: what the
    /// title makes of nothing (0, or the offset its lookup adds to 0).
    Read { reg: Reg, holds: &'static [u64], field: u64 },
    /// The same with 0 in the register, and only where `so` agrees.
    ReadIf { reg: Reg, field: u64, so: fn(&CONTEXT) -> bool },
    /// A read anywhere behind `reg`, which holds 0 (an array not made yet).
    ReadBehind(Reg),
    /// A stop of the title's own (`int3`), where `so` agrees.
    Stop { so: fn(&CONTEXT) -> bool },
}

/// How the title goes on.
#[derive(Clone, Copy)]
enum Answer {
    /// At this place, with `eax` set where the title reads an answer there.
    At(usize, Option<u32>),
    /// With the same read of these bytes: the register then holds their address.
    Instead(&'static Zeros),
    /// At this place once `until` agrees, asked for [`LONGEST_WAIT`] at most.
    /// If it never does, the fault stays one.
    Once { until: fn(&CONTEXT) -> bool, at: usize },
}

/// Zeros in the place of an object that is not there, on a boundary any of the
/// title's reads may ask for.
#[repr(C, align(64))]
struct Zeros([u8; 64]);

static ZEROS: Zeros = Zeros([0; 64]);

/// Code of the image: where, how many bytes, and their FNV-1a.
type Code = (usize, usize, u64);

struct Place {
    /// Its name in `VICTORY_TITLE_FAULTS_SKIP`. Places of one cause share it.
    name: &'static str,
    /// The instruction that faults.
    at: usize,
    fault: Fault,
    answer: Answer,
    /// The code around the fault, and where the title goes on.
    code: &'static [Code],
    /// What happened, for the log.
    what: &'static str,
}

const fn read(reg: Reg, field: u64) -> Fault {
    Fault::Read { reg, holds: &[0], field }
}

fn always(_: &CONTEXT) -> bool {
    true
}

/// `N` bytes at `at`, if they can be read.
fn bytes<const N: usize>(at: u64) -> Option<[u8; N]> {
    let mut found = [0; N];
    diagnostic_read(at as usize, &mut found).then_some(found)
}

/// Whether the asker for a streamed object's kind can take "none" for an
/// answer. One cannot: opening a pack registers the pack itself and uses the
/// handle it gets back as an index without a look at it, so "none" there would
/// become a write outside of the array. It is known by where the lookup and
/// its caller return to, whose frames the title's code fixes.
fn may_have_no_kind(ctx: &CONTEXT) -> bool {
    const FAULT: u64 = 0x56_edab;
    const OPENS_A_PACK: [(u64, u64); 2] = [(0x38, 0x258_e252), (0xc8, 0x1de_eaef)];
    let returns_to = |(slot, to): (u64, u64)| {
        bytes(ctx.Rsp.wrapping_add(slot)).map(u64::from_le_bytes) == Some(ctx.Rip.wrapping_add(to - FAULT))
    };
    !OPENS_A_PACK.into_iter().all(returns_to)
}

/// Whether the parent in `rsi` has room for the object in `rdi` when it is put
/// at the first slot: for this one frame its parts then stand in a neighbour's
/// place, and must not reach past the parent's last.
fn parent_has_room(ctx: &CONTEXT) -> bool {
    let room = |field: u64| bytes(ctx.Rsi.wrapping_add(field)).map(u32::from_le_bytes);
    if bytes(ctx.Rdi.wrapping_add(0x30)) != Some([0xc_u8]) {
        return room(0x358).is_some_and(|slots| slots != 0);
    }
    // Kind 12 has as many parts as its own table says.
    let parts = bytes(ctx.Rdi.wrapping_add(0x110)).map(u64::from_le_bytes).filter(|&table| table != 0);
    let count = parts.and_then(|table| bytes(table.wrapping_add(0x98))).map(u16::from_le_bytes);
    count.zip(room(0x364)).is_some_and(|(count, slots)| u32::from(count) <= slots)
}

/// The low half of the head of the job contexts' free list when none is free.
const NO_CONTEXT: u64 = 0x1_fffe;

/// The stop reached with an empty list of contexts, and not the ones beside it
/// (`rsi` tells the way there apart).
fn ran_out_of_contexts(ctx: &CONTEXT) -> bool {
    ctx.Rax & 0xffff_ffff == NO_CONTEXT && ctx.Rsi == 0xffff_ffff_0000_0000
}

/// Whether the pool in `rcx` has a free context now.
fn context_came_back(ctx: &CONTEXT) -> bool {
    bytes(ctx.Rcx.wrapping_add(0x20)).map(u64::from_le_bytes).is_some_and(|head| head & 0xffff_ffff != NO_CONTEXT)
}

const LONGEST_WAIT: Duration = Duration::from_secs(5);

const NO_CONTACTS: &str = "a character's list of contacts was gone while its count was not: no ground";
const HALF_GONE: &str = "an object broke in two and one half was gone before what hung on it went over: left out";
const NO_DIRT: &str = "a vehicle had not the part that holds its items as dirt was put on it: none is";

/// A read of the part with a vehicle's items, which the title's lookup gives
/// from 0x10 on: without one it gives 0x10. With zeros the title takes its own
/// way for a vehicle that gets no dirt.
const fn items(at: usize, field: u64, code: &'static [Code]) -> Place {
    Place {
        name: "dirt",
        at,
        fault: Fault::Read { reg: Reg::Rax, holds: &[0x10], field },
        answer: Answer::Instead(&ZEROS),
        code,
        what: NO_DIRT,
    }
}

const fn slot(at: usize, field: u64, code: &'static [Code]) -> Place {
    Place {
        name: "slot",
        at,
        fault: Fault::ReadIf { reg: Reg::R12, field, so: parent_has_room },
        answer: Answer::Instead(&ZEROS),
        code,
        what: "an object had no slot in its parent this frame: the first one",
    }
}

/// A read of the way into a road junction where the lookup answer is not tested.
const fn junction(at: usize, then: usize, code: &'static [Code], what: &'static str) -> Place {
    Place { name: "junction", at, fault: read(Reg::Rax, 0x8c), answer: Answer::At(then, None), code, what }
}

static PLACES: [Place; 26] = [
    // Three tables are asked for a streamed object, and only the first two
    // answers are tested. 255 is the kind the caller's own table answers
    // "none" for. Met at the end of loading, on some PCs at every start.
    Place {
        name: "kind",
        at: 0x56_edab,
        fault: Fault::ReadIf { reg: Reg::Rax, field: 0xe, so: may_have_no_kind },
        answer: Answer::At(0x56_edae, Some(0xff)),
        code: &[(0x56_eda6, 8, 0xf9d7_f069_4e8e_8b87), (0x56_edae, 3, 0x0672_3518_8626_e368)],
        what: "a streamed object is in none of the tables that know its kind: it has none",
    },
    // Its size, asked of the same three: the title answers 0 for one without.
    Place {
        name: "kind",
        at: 0x28c_debd,
        fault: read(Reg::Rax, 0xf),
        answer: Answer::Instead(&ZEROS),
        code: &[(0x28c_deb8, 9, 0x6aab_8f3c_4d98_e054), (0x28c_dec1, 2, 0x08c4_b307_b567_a71b)],
        what: "a streamed object is in none of the tables that know its size: 0",
    },
    // The ground under a character, three searches in what it touches.
    Place {
        name: "ground",
        at: 0x33a_e9a0,
        fault: Fault::ReadBehind(Reg::Rcx),
        answer: Answer::At(0x33a_e9d9, Some(0)),
        code: &[(0x33a_e99c, 10, 0x37c9_42b1_47be_8f72), (0x33a_e9d9, 4, 0x83cc_bfda_3ffc_6fa8)],
        what: NO_CONTACTS,
    },
    Place {
        name: "ground",
        at: 0x33a_e356,
        fault: Fault::ReadBehind(Reg::Rcx),
        answer: Answer::At(0x33a_e309, Some(0)),
        code: &[(0x33a_e352, 10, 0x37c9_42b1_47be_8f72), (0x33a_e309, 2, 0x09fd_9107_b671_a599)],
        what: NO_CONTACTS,
    },
    Place {
        name: "ground",
        at: 0x33a_db05,
        fault: Fault::ReadBehind(Reg::Rax),
        answer: Answer::At(0x33a_dee9, None),
        code: &[(0x33a_dafd, 14, 0x71ce_3e35_295d_2b64), (0x33a_dee9, 2, 0x07f7_d707_b4b8_cae3)],
        what: NO_CONTACTS,
    },
    // A search for a character that is free meets one just made.
    Place {
        name: "character",
        at: 0x4be_bb60,
        fault: read(Reg::Rax, 0x650),
        answer: Answer::At(0x4be_bbb1, None),
        code: &[(0x4be_bb5b, 12, 0xefb7_995c_4df1_e078), (0x4be_bbb1, 8, 0x8296_7022_d01e_2e2d)],
        what: "a search for a free character met one that has no tasks yet: it is not free",
    },
    // A mod's host can ask for the running script before the world is there.
    Place {
        name: "nameless",
        at: 0x20f_36d9,
        fault: read(Reg::Rax, 0x2b8),
        answer: Answer::At(0x20f_36df, Some(0)),
        code: &[(0x20f_36d4, 11, 0x3f08_3668_931e_cf29), (0x20f_36df, 5, 0xf232_f5da_baaa_2fc2)],
        what: "a script's name was asked for where no script ran: none",
    },
    // What was fixed to an object that broke goes over to its other half. The
    // title goes on to the next thing that was fixed to it.
    Place {
        name: "halves",
        at: 0x131_a8c5,
        fault: read(Reg::Rcx, 0),
        answer: Answer::At(0x131_ab2a, None),
        code: &[(0x131_a8c2, 12, 0xaa62_1d85_6bdd_61df), (0x131_ab2a, 10, 0x64a3_2083_8489_d92a)],
        what: HALF_GONE,
    },
    Place {
        name: "halves",
        at: 0x131_a90e,
        fault: read(Reg::Rcx, 0),
        answer: Answer::At(0x131_ab2a, None),
        code: &[(0x131_a906, 11, 0xafdc_fee3_d693_4374), (0x131_ab2a, 10, 0x64a3_2083_8489_d92a)],
        what: HALF_GONE,
    },
    // Stops of the title's own, after which it goes on by itself where a
    // debugger lets it. The piece of the paths stays, as in the two stores
    // beside it, which look before they ask.
    Place {
        name: "paths",
        at: 0x1bb_686b,
        fault: Fault::Stop { so: always },
        answer: Answer::At(0x1bb_686c, None),
        code: &[(0x1bb_6867, 5, 0xeeec_b15a_7e6e_15d9), (0x1bb_686c, 3, 0x27e7_1919_bb08_06b5)],
        what: "a piece of the walkers' paths was still in use as they were emptied: it stays",
    },
    // The title has cleared the pool's marks right before it stops, and takes
    // the pool down right after.
    Place {
        name: "scripts",
        at: 0x3dd_e8ad,
        fault: Fault::Stop { so: always },
        answer: Answer::At(0x3dd_e8ae, None),
        code: &[(0x3dd_e89c, 18, 0xe0e3_dc1c_d756_f933), (0x3dd_e8ae, 4, 0x2d64_8bf5_560a_5b6c)],
        what: "a pool of the scripts' objects still had some as the session ended: taken down all the same",
    },
    // The title stops where it could wait. The wait is here, and the title
    // then takes a context as if it had just come.
    Place {
        name: "contexts",
        at: 0x8f_67e7,
        fault: Fault::Stop { so: ran_out_of_contexts },
        answer: Answer::Once { until: context_came_back, at: 0x8f_660e },
        code: &[(0x8f_660e, 15, 0xf888_3876_4eeb_7d64), (0x8f_67e7, 1, 0xaf64_814c_8603_04eb)],
        what: "the contexts of the frame's jobs were all taken: waited for one",
    },
    // No table yet, so nothing is found. (A table that is there and full of
    // graves is `stability.rs`'s `entity_lookup`.)
    Place {
        name: "table",
        at: 0x50e_b81a,
        fault: Fault::ReadBehind(Reg::Rdx),
        answer: Answer::At(0x50e_b910, None),
        code: &[(0x50e_b80f, 16, 0x199f_4a7f_1f40_3c63), (0x50e_b910, 8, 0xf738_e23d_24ea_6e9d)],
        what: "the table of what the frame draws was not made yet: nothing found",
    },
    // One job notes every object's slot in its parent's matrices each frame;
    // later jobs read it unchecked for an object that is not in the list.
    slot(0x4f1_3bad, 4, &[(0x4f1_3b91, 13, 0x74d4_73f7_b218_dafe), (0x4f1_3bad, 6, 0xac79_7477_6189_fe2e)]),
    slot(0x4f1_4120, 6, &[(0x4f1_4116, 16, 0xe873_8a17_9c3b_8d94)]),
    // An object whose first word is empty, or has nothing but the mark (2) for
    // which the function leaves by its other way, has no kind to look up.
    Place {
        name: "collector",
        at: 0x6e_03db,
        fault: Fault::Read { reg: Reg::Rax, holds: &[0, 2], field: 8 },
        answer: Answer::At(0x6e_039a, None),
        code: &[(0x6e_03db, 4, 0xcabe_17da_68a2_95a4), (0x6e_039a, 17, 0xd3ea_d9d8_62df_e0a1)],
        what: "the scripts' collector met an object without a kind: passed over",
    },
    // With 0 the way up ends at the thing without an object; what comes after
    // looks for itself.
    Place {
        name: "chain",
        at: 0x73_6546,
        fault: read(Reg::Rax, 0x1a),
        answer: Answer::Instead(&ZEROS),
        code: &[(0x73_6546, 8, 0x85be_ee6d_aa5e_c9e5)],
        what: "the last of the things that hang on each other had lost its object: the way up ends there",
    },
    // A helper leaves as one that comes when the work is over does, which
    // takes back what it had counted until here.
    Place {
        name: "helper",
        at: 0x4ba_e4fb,
        fault: read(Reg::Rdi, 0x170),
        answer: Answer::At(0x4ba_e5ff, None),
        code: &[(0x4ba_e4fb, 9, 0x2be6_4b2c_4c82_a739), (0x4ba_e5ff, 6, 0x9397_ec04_b950_36fa)],
        what: "a thread came to help with moving bodies when that work was over and gone: it leaves again",
    },
    items(0x96_79b9, 0x1c, &[(0x96_79b4, 8, 0xc417_521b_5b17_0f23)]),
    items(0x96_7af3, 0x10, &[(0x96_7aee, 12, 0xc4ae_8afa_a933_2d19)]),
    items(0x96_7c4e, 0x10, &[(0x96_7c49, 12, 0x42f9_3310_7095_5756)]),
    // A walk over an object's parts checks the part for one question, then
    // reads what it belongs to unchecked. Seen right after a teleport; skip
    // to the next part as when it belongs to nothing.
    Place {
        name: "gone",
        at: 0xf4_e711,
        fault: read(Reg::Rax, 0x58),
        answer: Answer::At(0xf4_e887, None),
        code: &[(0xf4_e711, 8, 0xed7c_f1b1_2704_8753), (0xf4_e887, 11, 0x807d_ae4b_6e30_63a6)],
        what: "a part of an object was gone as the title walked through them: skipped",
    },
    // Distance and ETA to a vehicle's destination junction read the looked-up
    // way-in without checking if the junction unloaded (e.g. after teleport).
    junction(
        0x4f4_a401,
        0x4f4_a419,
        &[(0x4f4_a401, 16, 0x0fec_5f5a_da79_d18a), (0x4f4_a419, 5, 0xa239_e021_3023_331d)],
        "a vehicle's junction was gone while computing arrival time: no time",
    ),
    junction(
        0x4f4_a598,
        0x4f4_a4a3,
        &[(0x4f4_a598, 12, 0xc41b_99a6_58ec_c1b7), (0x4f4_a4a3, 4, 0x2b8f_63ee_33d5_a5df)],
        "a vehicle's junction was gone while computing way in: unknown",
    ),
    junction(
        0x4f4_a5bb,
        0x4f4_a4a3,
        &[(0x4f4_a5bb, 12, 0x5d44_8fa0_1ea9_3b65), (0x4f4_a4a3, 4, 0x2b8f_63ee_33d5_a5df)],
        "a vehicle's junction was gone while computing time to it: unknown",
    ),
    junction(
        0x4f4_a603,
        0x4f4_a742,
        &[(0x4f4_a603, 12, 0xe3f7_308d_f2a9_cc09), (0x4f4_a742, 7, 0x5236_6b1c_4c91_b3f1)],
        "a vehicle's junction was gone as it set out: treated as no way in",
    ),
];

/// The name of [`crate::script_reads`] among those that can be left alone.
const SCRIPT_READS: &str = "scriptread";

/// The known image, 0 without it or with the guard off.
static BASE: AtomicUsize = AtomicUsize::new(0);
/// The places that answer, a bit each.
static LIVE: AtomicU64 = AtomicU64::new(0);
/// Answers so far, by place.
static COUNTS: [AtomicU64; PLACES.len()] = [const { AtomicU64::new(0) }; PLACES.len()];
const _: () = assert!(PLACES.len() <= u64::BITS as usize);

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &b| (hash ^ u64::from(b)).wrapping_mul(0x100_0000_01b3))
}

/// Whether `code` is in the image at `base` now. No use of the heap.
fn stands(base: usize, &(at, len, hash): &Code) -> bool {
    let mut found = [0u8; 32];
    found.get_mut(..len).is_some_and(|found| diagnostic_read(base + at, found) && fnv1a(found) == hash)
}

/// What [`enable_title_faults`] found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TitleFaults {
    /// Places that answer.
    pub live: usize,
    /// Names of places whose code is not the image's (a patch of ours or of a
    /// mod's), which are left alone.
    pub changed: Vec<&'static str>,
}

/// Turns the guard on for the image at `base` whose BLAKE3 is `hash`, if it is
/// the known one (`None` otherwise). `skip` holds names of places to leave
/// alone, with commas between them. Call after the title's code was patched
/// and before it runs.
pub fn enable_title_faults(hash: &str, base: usize, skip: &str) -> Option<TitleFaults> {
    BASE.store(0, Relaxed);
    if hash != TITLE_HASH || base == 0 {
        return None;
    }
    let left_alone = |name: &str| skip.split(',').any(|s| s.trim().eq_ignore_ascii_case(name));
    let mut found = TitleFaults::default();
    let mut live = 0u64;
    for (i, place) in PLACES.iter().enumerate() {
        if left_alone(place.name) {
            continue;
        }
        if place.code.iter().all(|code| stands(base, code)) {
            live |= 1 << i;
            found.live += 1;
        } else {
            found.changed.push(place.name);
        }
    }
    if !left_alone(SCRIPT_READS) {
        if crate::script_reads::enable(base) {
            found.live += 1;
        } else {
            found.changed.push(SCRIPT_READS);
        }
    }
    LIVE.store(live, Relaxed);
    BASE.store(base, Relaxed);
    Some(found)
}

/// For the exception handler: whether `ctx` now goes on past the fault. If
/// not, nothing was changed.
pub(crate) fn recover(fault: &EXCEPTION_RECORD, ctx: &mut CONTEXT) -> bool {
    let base = BASE.load(Relaxed);
    if base == 0 {
        return false;
    }
    // (Told apart from the places here by where they are.)
    if crate::script_reads::recover(fault, ctx, |at| gets_on(at, Instant::now())) {
        return true;
    }
    let at = (fault.ExceptionAddress as usize).wrapping_sub(base);
    let Some(i) = PLACES.iter().position(|place| place.at == at) else {
        return false;
    };
    if LIVE.load(Relaxed) >> i & 1 == 0 {
        return false;
    }
    let before = *ctx;
    if !answer(&PLACES[i], base, fault, ctx, stands) {
        return false;
    }
    if !gets_on(i, Instant::now()) {
        *ctx = before;
        return false;
    }
    COUNTS[i].fetch_add(1, Relaxed);
    true
}

/// Whether `fault` is what is wrong at the place.
fn is_the_fault(kind: Fault, fault: &EXCEPTION_RECORD, ctx: &mut CONTEXT) -> bool {
    if fault.ExceptionFlags != 0 || fault.ExceptionAddress as usize != ctx.Rip as usize {
        return false;
    }
    // The first word is 0 for a read, the second the address.
    let read = |at: Option<u64>| {
        fault.ExceptionCode == EXCEPTION_ACCESS_VIOLATION
            && fault.NumberParameters == 2
            && fault.ExceptionInformation[0] == 0
            && at.is_none_or(|at| fault.ExceptionInformation[1] as u64 == at)
    };
    match kind {
        Fault::Read { reg, holds, field } => {
            let held = *reg.of(ctx);
            holds.contains(&held) && read(Some(held + field))
        }
        Fault::ReadIf { reg, field, so } => *reg.of(ctx) == 0 && read(Some(field)) && so(ctx),
        Fault::ReadBehind(reg) => *reg.of(ctx) == 0 && read(None),
        Fault::Stop { so } => fault.ExceptionCode == EXCEPTION_BREAKPOINT && so(ctx),
    }
}

/// Has `ctx` go on with `place`'s answer, if the fault is the one it is for.
fn answer(
    place: &Place,
    base: usize,
    fault: &EXCEPTION_RECORD,
    ctx: &mut CONTEXT,
    stands: impl Fn(usize, &Code) -> bool,
) -> bool {
    if !is_the_fault(place.fault, fault, ctx) || !place.code.iter().all(|code| stands(base, code)) {
        return false;
    }
    match place.answer {
        Answer::At(at, value) => {
            if let Some(value) = value {
                ctx.Rax = value.into();
            }
            ctx.Rip = (base + at) as u64;
        }
        Answer::Instead(zeros) => {
            let (Fault::Read { reg, .. } | Fault::ReadIf { reg, .. } | Fault::ReadBehind(reg)) = place.fault else {
                return false;
            };
            *reg.of(ctx) = zeros.0.as_ptr() as u64;
        }
        Answer::Once { until, at } => {
            let since = Instant::now();
            while !until(ctx) {
                if since.elapsed() >= LONGEST_WAIT {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            ctx.Rip = (base + at) as u64;
        }
    }
    true
}

/// More answers for one place on one thread, each within [`CLOSE_BY`] of the
/// first, are a loop that does not get on. (A walk over the objects around the
/// player asks some hundreds of times in a frame.)
const MOST_ANSWERS: u32 = 4096;
const CLOSE_BY: Duration = Duration::from_millis(100);

thread_local! {
    // Plain data, so nothing runs for it as a thread ends: the place, since
    // when, and how often.
    static REPEATED: Cell<(usize, Option<Instant>, u32)> = const { Cell::new((0, None, 0)) };
}

/// Counts an answer for `place` on this thread: false once it repeats without
/// the title getting on.
fn gets_on(place: usize, now: Instant) -> bool {
    REPEATED
        .try_with(|repeated| {
            let (last, since, times) = repeated.get();
            let again = last == place && since.is_some_and(|since| now.saturating_duration_since(since) < CLOSE_BY);
            let (since, times) = if again { (since, times + 1) } else { (Some(now), 1) };
            repeated.set((place, since, times));
            times <= MOST_ANSWERS
        })
        .unwrap_or(false)
}

/// Each place answered so far: what happened, its name, where it is, and how
/// often. No use of the heap, for the crash report.
pub(crate) fn answered(mut each: impl FnMut(&'static str, &'static str, usize, u64)) {
    for (place, count) in PLACES.iter().zip(&COUNTS) {
        let n = count.load(Relaxed);
        if n != 0 {
            each(place.what, place.name, place.at, n);
        }
    }
    if let Some((n, last)) = crate::script_reads::answered() {
        each("a script read through nothing: 0", SCRIPT_READS, last, n);
    }
}

/// What there is to say since the last call: a place's first answer, then each
/// doubling. For the one thread that asks now and then.
pub fn title_fault_news() -> Option<String> {
    static SAID: [AtomicU64; PLACES.len()] = [const { AtomicU64::new(0) }; PLACES.len()];
    static SCRIPTS_SAID: AtomicU64 = AtomicU64::new(0);
    let scripts = crate::script_reads::answered().map_or(0, |(n, _)| n);
    let before = SCRIPTS_SAID.load(Relaxed);
    let mut news = scripts > before && scripts >= 2 * before;
    if news {
        SCRIPTS_SAID.store(scripts, Relaxed);
    }
    for (said, count) in SAID.iter().zip(&COUNTS) {
        let (before, now) = (said.load(Relaxed), count.load(Relaxed));
        if now > before && now >= 2 * before {
            said.store(now, Relaxed);
            news = true;
        }
    }
    if !news {
        return None;
    }
    let mut all = Vec::new();
    answered(|what, name, at, n| all.push(format!("{what} [{name}, +{at:#x}, {n}x]")));
    Some(all.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE_AT: usize = 0x1_8000_0000;

    /// The fault `place` is for, with every other register at a value of its own.
    fn faulting(place: &Place) -> (EXCEPTION_RECORD, CONTEXT) {
        // SAFETY: both are plain numbers and pointers, for which zeros are values.
        let (mut fault, mut ctx): (EXCEPTION_RECORD, CONTEXT) = unsafe { std::mem::zeroed() };
        (ctx.Rax, ctx.Rcx, ctx.Rdx, ctx.Rdi, ctx.R12) = (0x7771, 0x7772, 0x7773, 0x7774, 0x7775);
        ctx.Rip = (BASE_AT + place.at) as u64;
        fault.ExceptionAddress = ctx.Rip as *mut _;
        (fault.ExceptionCode, fault.NumberParameters) = (EXCEPTION_ACCESS_VIOLATION, 2);
        match place.fault {
            Fault::Read { reg, holds, field } => {
                *reg.of(&mut ctx) = holds[0];
                fault.ExceptionInformation[1] = (holds[0] + field) as usize;
            }
            Fault::ReadIf { reg, field, .. } => {
                *reg.of(&mut ctx) = 0;
                fault.ExceptionInformation[1] = field as usize;
            }
            Fault::ReadBehind(reg) => {
                *reg.of(&mut ctx) = 0;
                fault.ExceptionInformation[1] = 0x40;
            }
            Fault::Stop { .. } => (fault.ExceptionCode, fault.NumberParameters) = (EXCEPTION_BREAKPOINT, 1),
        }
        (fault, ctx)
    }

    /// The places whose fault needs nothing in memory to be the one.
    fn plain() -> impl Iterator<Item = &'static Place> {
        PLACES.iter().filter(|p| {
            !matches!(p.fault, Fault::ReadIf { .. }) && !matches!(p.answer, Answer::Once { .. })
        })
    }

    #[test]
    fn each_place_goes_on_with_its_answer() {
        for place in plain() {
            let (fault, mut ctx) = faulting(place);
            let before = ctx.Rip;
            assert!(answer(place, BASE_AT, &fault, &mut ctx, |_, _| true), "{:#x}", place.at);
            match place.answer {
                Answer::At(at, value) => {
                    assert_eq!(ctx.Rip, (BASE_AT + at) as u64);
                    if let Some(value) = value {
                        assert_eq!(ctx.Rax, u64::from(value));
                    }
                }
                Answer::Instead(zeros) => {
                    let (Fault::Read { reg, .. } | Fault::ReadIf { reg, .. } | Fault::ReadBehind(reg)) = place.fault
                    else {
                        panic!("{:#x}: nothing to read instead", place.at)
                    };
                    assert_eq!(ctx.Rip, before, "the same read again");
                    assert_eq!(*reg.of(&mut ctx), zeros.0.as_ptr() as u64);
                }
                Answer::Once { .. } => unreachable!("left out of the plain ones"),
            }
        }
    }

    #[test]
    fn a_read_answered_with_zeros_stays_inside_them() {
        for place in PLACES.iter().filter(|p| matches!(p.answer, Answer::Instead(_))) {
            let (Fault::Read { field, .. } | Fault::ReadIf { field, .. }) = place.fault else {
                panic!("{:#x}: a read with a known field only", place.at)
            };
            assert!(field + 16 <= size_of::<Zeros>() as u64, "{:#x}", place.at);
        }
    }

    #[test]
    fn anything_else_at_a_place_stays_a_crash() {
        for place in plain() {
            let refused = |change: &dyn Fn(&mut EXCEPTION_RECORD, &mut CONTEXT), why: &str| {
                let (mut fault, mut ctx) = faulting(place);
                change(&mut fault, &mut ctx);
                let (rip, rax) = (ctx.Rip, ctx.Rax);
                assert!(!answer(place, BASE_AT, &fault, &mut ctx, |_, _| true), "{:#x}: {why}", place.at);
                assert_eq!((ctx.Rip, ctx.Rax), (rip, rax), "{:#x}: {why}", place.at);
            };
            refused(&|f, _| f.ExceptionFlags = 1, "not to be continued");
            refused(&|_, c| c.Rip += 1, "another instruction");
            if matches!(place.fault, Fault::Stop { .. }) {
                refused(&|f, _| f.ExceptionCode = EXCEPTION_ACCESS_VIOLATION, "a read and not a stop");
                continue;
            }
            refused(&|f, _| f.ExceptionInformation[0] = 1, "a write");
            refused(&|f, _| f.ExceptionCode = EXCEPTION_BREAKPOINT, "a stop and not a read");
            if let Fault::Read { reg, .. } | Fault::ReadBehind(reg) = place.fault {
                refused(&|_, c| *reg.of(c) = 0x5000, "an object that is there");
            }
            if matches!(place.fault, Fault::Read { .. }) {
                refused(&|f, _| f.ExceptionInformation[1] += 0x100, "another address");
            }
        }
    }

    #[test]
    fn changed_code_is_left_alone() {
        for place in plain() {
            for changed in place.code {
                let (fault, mut ctx) = faulting(place);
                assert!(!answer(place, BASE_AT, &fault, &mut ctx, |_, code| code.0 != changed.0), "{:#x}", place.at);
            }
        }
    }

    #[test]
    fn a_pack_that_asks_for_its_own_kind_is_not_told_none() {
        let place = &PLACES[0];
        let mut stack = [0u64; 32];
        let (fault, mut ctx) = faulting(place);
        ctx.Rsp = stack.as_ptr() as u64;
        assert!(answer(place, BASE_AT, &fault, &mut ctx, |_, _| true), "any other asker");
        assert_eq!(ctx.Rax, 0xff);
        stack[0x38 / 8] = (BASE_AT + 0x258_e252) as u64;
        stack[0xc8 / 8] = (BASE_AT + 0x1de_eaef) as u64;
        let (fault, mut ctx) = faulting(place);
        ctx.Rsp = std::hint::black_box(stack.as_ptr()) as u64;
        assert!(!answer(place, BASE_AT, &fault, &mut ctx, |_, _| true), "the pack itself");
    }

    #[test]
    fn a_slot_is_given_only_where_the_parent_has_room() {
        let place = PLACES.iter().find(|p| p.name == "slot").expect("in the list");
        let object = [0u8; 0x120];
        let mut parent = [0u8; 0x380];
        let ask = |parent: &[u8]| {
            let (fault, mut ctx) = faulting(place);
            (ctx.Rsi, ctx.Rdi) = (parent.as_ptr() as u64, object.as_ptr() as u64);
            answer(place, BASE_AT, &fault, &mut ctx, |_, _| true)
        };
        assert!(!ask(&parent), "a parent without slots");
        parent[0x358] = 1;
        assert!(ask(std::hint::black_box(&parent)));
    }

    #[test]
    fn running_out_of_contexts_waits_for_one() {
        let place = PLACES.iter().find(|p| p.name == "contexts").expect("in the list");
        let pool = [0u64; 5];
        let (fault, mut ctx) = faulting(place);
        (ctx.Rax, ctx.Rsi, ctx.Rcx) = (7 << 32 | NO_CONTEXT, 0xffff_ffff_0000_0000, pool.as_ptr() as u64);
        assert!(answer(place, BASE_AT, &fault, &mut ctx, |_, _| true));
        assert_eq!(ctx.Rip, (BASE_AT + 0x8f_660e) as u64);
        // The stops beside it are other faults.
        let (fault, mut ctx) = faulting(place);
        assert!(!answer(place, BASE_AT, &fault, &mut ctx, |_, _| true));
    }

    #[test]
    fn a_place_that_does_not_get_on_is_given_up() {
        std::thread::spawn(|| {
            let start = Instant::now();
            for _ in 0..MOST_ANSWERS {
                assert!(gets_on(3, start));
            }
            assert!(!gets_on(3, start), "a loop");
            assert!(gets_on(4, start), "another place");
            for frame in 1..=3 * MOST_ANSWERS {
                assert!(gets_on(3, start + CLOSE_BY * frame), "now and then is no loop");
            }
        })
        .join()
        .expect("no assertion failed");
    }

    #[test]
    fn an_unknown_image_is_left_alone() {
        assert_eq!(enable_title_faults("0123", BASE_AT, ""), None);
        assert_eq!(enable_title_faults(TITLE_HASH, 0, ""), None);
        let (fault, mut ctx) = faulting(&PLACES[1]);
        assert!(!recover(&fault, &mut ctx));
    }

    #[test]
    fn the_places_are_listed_once_and_prove_the_fault() {
        for (i, place) in PLACES.iter().enumerate() {
            assert!(!PLACES[..i].iter().any(|other| other.at == place.at), "{:#x} twice", place.at);
            assert!(place.code.iter().all(|code| (1..=32).contains(&code.1)), "{:#x}", place.at);
            let covered = |at: usize| place.code.iter().any(|&(start, len, _)| (start..start + len).contains(&at));
            assert!(covered(place.at), "{:#x}: the fault itself", place.at);
            if let Answer::At(at, _) | Answer::Once { at, .. } = place.answer {
                assert!(covered(at), "{:#x}: where it goes on", place.at);
            }
        }
    }

    /// Reads the player's own copy, so it runs only where one is named.
    #[test]
    fn the_code_of_every_place_is_in_the_title() {
        let Some(exe) = std::env::var_os("VICTORY_TEST_TITLE") else { return };
        let bytes = std::fs::read(exe).expect("the title named by VICTORY_TEST_TITLE");
        let prepared = crate::prepare_owned(bytes).expect("a title");
        assert_eq!(prepared.original_hash.to_hex().as_str(), TITLE_HASH);
        for place in &PLACES {
            for &(at, len, hash) in place.code {
                let start = prepared.info.rva_to_file_offset(at as u32).expect("in a section") as usize;
                assert_eq!(fnv1a(&prepared.bytes[start..start + len]), hash, "{:#x}: {at:#x}", place.at);
            }
        }
    }
}
