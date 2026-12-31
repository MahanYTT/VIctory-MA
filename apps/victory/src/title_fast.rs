//! Places in the title's own code that cost a PC's processor much more than
//! they cost the console's, done with the same outcome in less time (retail
//! Series X|S 1.0.2.1).
//!
//! Unlike [`crate::title_opt`], whose experiments are off until asked for,
//! these are on by default: each writes the same bytes at the same places as
//! the title's, so there is nothing to choose but speed. Each has a switch all
//! the same, for a comparison or a mod that wants the title's code.
//!
//! - **Batch lists filled without a mask** (`VICTORY_BATCH_FILL`). For each
//!   batch the card sorts out, the title writes one number many times, eight at
//!   once through a mask it works out anew each time, also where the mask lets
//!   all eight through. AMD's processors have no fast path for a masked store
//!   and run it from microcode, in some dozens of steps. Plain stores write the
//!   same numbers: eights while eight are left, then one more that ends at the
//!   last number and overlaps the one before it, which changes nothing as they
//!   are all the same.
//! - **The loading screen does not hold up the load** (`VICTORY_LOAD_PACE`).
//!   One thread draws the loading screen and goes on with the load in between.
//!   Before each picture it asks the title's frame limiter whether it is time
//!   for one, and the limiter waits until it is, asleep for the first part and
//!   awake for the rest, so the load stands still for most of every picture.
//!   Here the limiter says at once that it is too early, and the load goes on.
//!   The screen keeps its 60 pictures a second. Only that one call changes;
//!   the limiter itself stays the title's everywhere else.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::patch_util::{env_enabled_by_default, is_retail_1021, matches_fnv64, within};

/// The fill loop with what leads to it and what follows, by FNV-1a.
const FILL_AROUND: [(usize, usize, u64); 4] = [
    (0x25d_8888, 58, 0x5bbd_69ce_b537_78c3),
    (0x25d_88c2, 11, 0x8732_a01c_d8e9_82b9),
    (0x25d_88cd, 50, 0xba6f_1cf4_7997_bfe9),
    (0x25d_88ff, 38, 0x0679_d4e0_7bc6_9f1b),
];
/// Its first fifty bytes, whole instructions that are entered at the first
/// alone. The rest of the title's loop is never reached again.
const FILL: usize = 0x25d_88cd;
/// The number stands eight times in `ymm0`, how many are wanted (at least one)
/// in `rcx`, where to in `r14`, and `rax` is 0. `rcx` and `r14` are read
/// afterwards and stay; `rax` and `rdx` are not. Both ways out go where the
/// title's loop ends, 88 bytes on.
const PLAIN_FILL: [u8; 50] = [
    0x48, 0x89, 0xca, // mov rdx, rcx
    0x48, 0x83, 0xe2, 0xf8, // and rdx, -8
    0x74, 0x18, // je few
    0xc4, 0xc1, 0x7e, 0x7f, 0x04, 0x86, // eight: vmovdqu [r14+rax*4], ymm0
    0x48, 0x83, 0xc0, 0x08, // add rax, 8
    0x48, 0x39, 0xd0, // cmp rax, rdx
    0x75, 0xf1, // jne eight
    0xc4, 0xc1, 0x7e, 0x7f, 0x44, 0x8e, 0xe0, // vmovdqu [r14+rcx*4-32], ymm0
    0xeb, 0x37, // jmp the end
    0xc4, 0xc1, 0x79, 0x7e, 0x04, 0x86, // few: vmovd [r14+rax*4], xmm0
    0x48, 0xff, 0xc0, // inc rax
    0x48, 0x39, 0xc8, // cmp rax, rcx
    0x75, 0xf2, // jne few
    0xeb, 0x27, // jmp the end
    0xcc,
];

/// The loading screen's update, and in it the call of the frame limiter.
const LOADING_UPDATE: (usize, usize, u64) = (0x4fd_1b20, 80, 0x97e4_649d_2d99_7b89);
const LOADING_LIMITER: usize = 0x4fd_1b5f;
/// `call +0x120530`.
const LIMITER_CALL: [u8; 5] = [0xe8, 0xcc, 0xe9, 0x14, 0xfb];

/// From one picture of the loading screen to the next.
const PICTURE: Duration = Duration::from_micros(16_600);
/// Asleep before it is asked again: the threads that read and unpack want the
/// processor more than this one does.
const PAUSE: Duration = Duration::from_micros(100);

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
    let known = |&(at, len, fnv): &(usize, usize, u64)| unsafe { matches_fnv64(base, size, at, len, fnv) };
    let say = |what: &str, switch: &str, done: Result<(), String>| match done {
        Ok(()) => tracing::info!("title: {what} ({switch})"),
        Err(why) => tracing::warn!(%why, "title: not placed: {what} ({switch})"),
    };
    if env_enabled_by_default("VICTORY_BATCH_FILL") {
        let done = if FILL_AROUND.iter().all(known) && within(size, FILL, PLAIN_FILL.len()) {
            // SAFETY: known code of the idle image, replaced by whole
            // instructions that leave behind what the title's leave.
            unsafe {
                let old = std::slice::from_raw_parts((base + FILL) as *const u8, PLAIN_FILL.len()).to_vec();
                victory_loader::patch(base + FILL, &old, &PLAIN_FILL).map_err(|e| e.to_string())
            }
        } else {
            Err("another code".to_owned())
        };
        say("batch lists are filled with plain stores", "VICTORY_BATCH_FILL", done);
    }
    if env_enabled_by_default("VICTORY_LOAD_PACE") {
        let done = if known(&LOADING_UPDATE) {
            // SAFETY: a call in known code of the idle image, of a function
            // without arguments whose answer is a byte, as `too_early`'s is.
            unsafe {
                victory_loader::call_site(base + LOADING_LIMITER, &LIMITER_CALL, too_early as *const () as usize)
                    .map_err(|e| e.to_string())
            }
        } else {
            Err("another code".to_owned())
        };
        say("the loading screen does not hold up the load", "VICTORY_LOAD_PACE", done);
    }
}

/// Whether it is too early for a picture at `now`, after the one at `last`.
fn early(last: &mut Option<Instant>, now: Instant) -> bool {
    let early = last.is_some_and(|last| now.saturating_duration_since(last) < PICTURE);
    if !early {
        *last = Some(now);
    }
    early
}

/// Stands in for the limiter at the loading screen's call: 1 for "no picture
/// yet", with which the title goes on with the load.
extern "system" fn too_early() -> u8 {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let early = early(&mut LAST.lock().unwrap_or_else(|e| e.into_inner()), Instant::now());
    if early {
        std::thread::sleep(PAUSE);
    }
    u8::from(early)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_loading_screen_has_sixty_pictures_a_second_and_nothing_waits_for_them() {
        let begin = Instant::now();
        let mut last = None;
        let pictures =
            (0..10_000).filter(|&n| !early(&mut last, begin + Duration::from_micros(100 * n))).count();
        assert!((59..=61).contains(&pictures), "{pictures} in a second");
        let asked = Instant::now();
        (0..10).for_each(|_| {
            too_early();
        });
        assert!(asked.elapsed() < Duration::from_millis(500));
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
        for (at, len, fnv) in FILL_AROUND.into_iter().chain([LOADING_UPDATE]) {
            assert_eq!(crate::patch_util::fnv64(there(at, len)), fnv, "{at:#x}");
        }
        assert_eq!(there(LOADING_LIMITER, 5), LIMITER_CALL);
    }

    #[test]
    fn the_limiter_call_names_the_limiter() {
        let to = i32::from_le_bytes(LIMITER_CALL[1..].try_into().unwrap());
        assert_eq!((LOADING_LIMITER as i64 + 5 + i64::from(to)) as usize, 0x12_0530);
    }

    /// Runs the very bytes over memory of the test's own and looks at each number
    /// written, those next to them included.
    #[test]
    #[cfg(all(windows, target_arch = "x86_64"))]
    fn the_plain_fill_writes_as_many_as_asked_and_none_beside_them() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree,
        };
        if !std::arch::is_x86_feature_detected!("avx2") {
            return;
        }
        // (r14 is kept, the arguments go where the loop wants them, and a return
        // lies where both ways out lead.) fill(count, to, value)
        let mut code = vec![
            0x41, 0x56, // push r14
            0x49, 0x89, 0xd6, // mov r14, rdx
            0xc4, 0xc1, 0x79, 0x6e, 0xc0, // vmovd xmm0, r8d
            0xc4, 0xe2, 0x7d, 0x58, 0xc0, // vpbroadcastd ymm0, xmm0
            0x31, 0xc0, // xor eax, eax
        ];
        let begin = code.len();
        code.extend_from_slice(&PLAIN_FILL);
        code.resize(begin + 88, 0xcc);
        code.extend_from_slice(&[0xc5, 0xf8, 0x77, 0x41, 0x5e, 0xc3]); // vzeroupper; pop r14; ret
        // SAFETY: a page of this test's own, given back at the end; the code
        // above follows the calling convention and writes where it is told.
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
            assert!(!page.is_null());
            std::ptr::copy_nonoverlapping(code.as_ptr(), page.cast(), code.len());
            let fill: extern "system" fn(u64, *mut u32, u32) = std::mem::transmute(page);
            for count in 1..=70usize {
                for before in 0..9 {
                    let mut numbers = vec![7u32; 96];
                    fill(count as u64, numbers.as_mut_ptr().add(before), 0xabcd_0123);
                    let expected = |i: usize| if (before..before + count).contains(&i) { 0xabcd_0123 } else { 7 };
                    assert!((0..96).all(|i| numbers[i] == expected(i)), "{count} from {before}");
                }
            }
            VirtualFree(page, 0, MEM_RELEASE);
        }
    }
}
