//! Water at the shore and in pools at the console's pace (retail Series X|S
//! 1.0.2.1, `VICTORY_WATER_PACE`).
//!
//! The title moves its small waters on by a thirtieth of a second in every
//! frame, whatever that frame took, because the console draws thirty a second.
//! On a PC the waves therefore ran twice as fast at 60 frames a second and
//! almost five times as fast at 144.
//!
//! One function of the title does a water's two passes and hands both the same
//! number: to the first as an argument, to the second by its address. Here both
//! get the time since that water was last done instead, a thirtieth at the most.
//! So a water comes out of a pause, or of a while out of sight, without a leap,
//! and below 30 frames a second it is as slow as on the console.
//!
//! The time is kept for each water and not for the frame, since the title skips
//! a water that has nothing to do: the next pass then makes up for the frames
//! between.
//!
//! On by default; `0` leaves the title's thirtieth. (From a GPL-3.0-or-later
//! port; both places were read again in the image.)

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::patch_util::{env_enabled_by_default, is_retail_1021, within};

/// A direct call of the title's and the function it goes to.
struct Call {
    at: usize,
    to: usize,
}

const FIRST: Call = Call { at: 0xaa_2a63, to: 0x88_d4f0 };
const SECOND: Call = Call { at: 0xaa_2a9a, to: 0xaa_2d40 };

impl Call {
    /// The instruction, which is the same wherever the image lies.
    fn bytes(&self) -> [u8; 5] {
        let mut all = [0xe8; 5];
        all[1..].copy_from_slice(&(self.to as i64 - (self.at + 5) as i64).to_le_bytes()[..4]);
        all
    }
}

/// The title's step in seconds, which is also the longest here.
const THIRTIETH: f32 = 1.0 / 30.0;
/// The shortest: for two frames that begin at once.
const LEAST: f32 = 0.001;

/// Waters the title has at once: the shore's and the pools', with room to spare.
const WATERS: usize = 4;

/// Where the first pass and the second really are.
static FIRST_IS: AtomicUsize = AtomicUsize::new(0);
static SECOND_IS: AtomicUsize = AtomicUsize::new(0);

/// A water by its address, when it was last done, and by how much it goes on.
#[derive(Clone, Copy)]
struct Done {
    water: usize,
    at: Instant,
    step: f32,
}

static DONE: Mutex<[Option<Done>; WATERS]> = Mutex::new([None; WATERS]);

fn step(since: Option<Duration>) -> f32 {
    since.map_or(THIRTIETH, |time| time.as_secs_f32().clamp(LEAST, THIRTIETH))
}

/// By how much `water` goes on at `now`. A water nobody knows yet takes a free
/// place, or that of the one done longest ago.
fn go_on(done: &mut [Option<Done>; WATERS], water: usize, now: Instant) -> f32 {
    let known = done.iter().position(|d| d.is_some_and(|d| d.water == water));
    let place = known.unwrap_or_else(|| {
        let oldest = (0..WATERS).min_by_key(|&n| done[n].map(|d| d.at));
        oldest.unwrap_or(0)
    });
    let before = done[place].filter(|_| known.is_some());
    let step = step(before.map(|d| now.saturating_duration_since(d.at)));
    done[place] = Some(Done { water, at: now, step });
    step
}

type First = extern "system" fn(usize, usize, u32, f32);
type Second = extern "system" fn(usize, usize, u32, *mut f32);

/// In place of the call of [`FIRST`].
extern "system" fn first(water: usize, list: usize, what: u32, _thirtieth: f32) {
    let step = go_on(&mut DONE.lock().unwrap_or_else(|e| e.into_inner()), water, Instant::now());
    // SAFETY: the function this call named, set before the title runs, with the
    // title's own arguments but for the time.
    unsafe { std::mem::transmute::<usize, First>(FIRST_IS.load(Relaxed))(water, list, what, step) }
}

/// In place of the call of [`SECOND`], which comes right after on the same
/// thread and for the same water.
extern "system" fn second(water: usize, list: usize, what: u32, time: *mut f32) {
    let done = *DONE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(done) = done.iter().flatten().find(|d| d.water == water) {
        // SAFETY: a number on the caller's own stack, which it hands over for
        // this call alone and does not read again.
        unsafe { time.write(done.step) };
    }
    // SAFETY: as in `first`.
    unsafe { std::mem::transmute::<usize, Second>(SECOND_IS.load(Relaxed))(water, list, what, time) }
}

/// Puts both in place, or neither.
///
/// # Safety
/// `base..base + size` is the mapped title image for `hash`, and none of its
/// code runs yet.
pub unsafe fn install(hash: &str, base: usize, size: usize) {
    if !is_retail_1021(hash) || !env_enabled_by_default("VICTORY_WATER_PACE") {
        return;
    }
    if [&FIRST, &SECOND].iter().any(|call| !within(size, call.at, 5) || !within(size, call.to, 1)) {
        return;
    }
    FIRST_IS.store(base + FIRST.to, Relaxed);
    SECOND_IS.store(base + SECOND.to, Relaxed);
    // The second first: alone it hands on the title's own number, as no water
    // is known then.
    for (call, ours) in [(&SECOND, second as *const () as usize), (&FIRST, first as *const () as usize)] {
        // SAFETY: a direct call in the idle image, whose bytes are compared, to
        // a function of the signature its own has.
        if let Err(why) = unsafe { victory_loader::call_site(base + call.at, &call.bytes(), ours) } {
            tracing::warn!(%why, "small waters: left at a thirtieth of a second a frame (VICTORY_WATER_PACE)");
            return;
        }
    }
    tracing::info!("small waters: go on by the time a frame took (VICTORY_WATER_PACE)");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ten_seconds_of_waves_take_ten_seconds_at_any_frame_rate() {
        for rate in [30u32, 45, 60, 144, 300] {
            let (mut done, began) = ([None; WATERS], Instant::now());
            let at = |n: u32| began + Duration::from_secs(10) * n / (10 * rate);
            go_on(&mut done, 1, at(0));
            let all: f32 = (1..=10 * rate).map(|n| go_on(&mut done, 1, at(n))).sum();
            assert!((all - 10.0).abs() < 0.02, "{rate}: {all}");
        }
    }

    #[test]
    fn each_water_has_a_time_of_its_own() {
        let (mut done, began) = ([None; WATERS], Instant::now());
        let at = |ms| began + Duration::from_millis(ms);
        assert_eq!([go_on(&mut done, 1, at(0)), go_on(&mut done, 2, at(0))], [THIRTIETH; 2]);
        assert!((go_on(&mut done, 1, at(10)) - 0.010).abs() < 1e-6);
        // The second was skipped for a frame and makes up for it.
        assert!((go_on(&mut done, 2, at(20)) - 0.020).abs() < 1e-6);
        // A pause is no leap, and two frames at once are no standstill.
        assert_eq!(go_on(&mut done, 1, at(9_000)), THIRTIETH);
        assert_eq!(go_on(&mut done, 1, at(9_000)), LEAST);
    }

    #[test]
    fn a_new_water_takes_the_place_of_the_oldest() {
        let (mut done, began) = ([None; WATERS], Instant::now());
        for water in 1..=WATERS + 1 {
            assert_eq!(go_on(&mut done, water, began + Duration::from_millis(water as u64)), THIRTIETH);
        }
        let mut there: Vec<_> = done.iter().flatten().map(|d| d.water).collect();
        there.sort_unstable();
        assert_eq!(there, (2..=WATERS + 1).collect::<Vec<_>>());
    }

    #[test]
    fn both_passes_get_the_same_time() {
        static GOT: Mutex<Vec<(u32, f32)>> = Mutex::new(Vec::new());
        extern "system" fn takes(_: usize, _: usize, what: u32, time: f32) {
            GOT.lock().unwrap().push((what, time));
        }
        extern "system" fn reads(_: usize, _: usize, what: u32, time: *mut f32) {
            // SAFETY: the test's own number.
            GOT.lock().unwrap().push((what, unsafe { *time }));
        }
        FIRST_IS.store(takes as *const () as usize, Relaxed);
        SECOND_IS.store(reads as *const () as usize, Relaxed);
        for _ in 0..2 {
            let mut time = 7.0;
            first(0x1000, 0x2000, 1, THIRTIETH);
            second(0x1000, 0x2000, 0, &mut time);
        }
        let got = GOT.lock().unwrap();
        assert_eq!(got.iter().map(|g| g.0).collect::<Vec<_>>(), [1, 0, 1, 0]);
        assert_eq!([got[0].1, got[1].1], [THIRTIETH; 2]);
        assert!(got[2].1 == got[3].1 && got[2].1 < THIRTIETH, "{got:?}");
    }

    /// Reads the player's own copy, so it runs only where one is named.
    #[test]
    fn both_calls_are_in_the_title() {
        let Some(exe) = std::env::var_os("VICTORY_TEST_TITLE") else { return };
        let file = std::fs::read(exe).expect("the title named by VICTORY_TEST_TITLE");
        let title = victory_loader::prepare_owned(file).expect("a title");
        for call in [FIRST, SECOND] {
            let from = title.info.rva_to_file_offset(call.at as u32).expect("in a section") as usize;
            assert_eq!(title.bytes[from..from + 5], call.bytes(), "{:#x}", call.at);
        }
    }
}
