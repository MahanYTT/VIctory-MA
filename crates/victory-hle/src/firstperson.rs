//! The title's first-person view, which no control of its reaches
//! (`victory_game::hooks::FirstPerson`): the settings' `first_person`, its
//! row of the menu, or F7.
//!
//! The title's own test for that view is true when its view mode is 2; its
//! camera selector then picks the first-person camera. While the view is
//! wanted, the mode is kept at 2 from the selector's entry ([`selecting`]),
//! which runs on the title's camera thread; no longer wanted, the value
//! found there is put back. [`View::Vehicles`] wants it only while the player
//! sits in a vehicle, so getting in and out changes the view.
//! The hook: `apps/victory` `hooks.rs` `first_person`.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

use crate::vehicle::Seat;

const FIRST_PERSON: u32 = 2;

/// Where the option puts the player in first person.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub enum View {
    #[default]
    Off,
    Everywhere,
    Vehicles,
}

impl View {
    /// The option's value (`crate::settings`).
    pub fn from_value(value: Option<f64>) -> Self {
        match value {
            Some(1.0) => Self::Everywhere,
            Some(2.0) => Self::Vehicles,
            _ => Self::Off,
        }
    }

    /// Whether this choice wants first person in `seat`.
    fn wants(self, seat: impl FnOnce() -> Seat) -> bool {
        match self {
            Self::Off => false,
            Self::Everywhere => true,
            Self::Vehicles => !matches!(seat(), Seat::None),
        }
    }
}

static VIEW: AtomicU8 = AtomicU8::new(View::Off as u8);
/// The view is first person now, whatever chose it.
static ON: AtomicBool = AtomicBool::new(false);
/// The mode is ours, and what the title's was.
static HELD: AtomicBool = AtomicBool::new(false);
static SAVED: AtomicU32 = AtomicU32::new(0);

/// The option's value. In vehicles only, the next camera selection finds the seat.
pub fn set(view: View) {
    VIEW.store(view as u8, Ordering::Release);
    if view != View::Vehicles {
        show(view == View::Everywhere);
    }
}

fn show(on: bool) {
    if ON.swap(on, Ordering::AcqRel) != on {
        victory_gpu::framewarp::set_first_person(on);
    }
}

fn view() -> View {
    match VIEW.load(Ordering::Acquire) {
        1 => View::Everywhere,
        2 => View::Vehicles,
        _ => View::Off,
    }
}

/// Whether the player sees in first person now.
pub fn on() -> bool {
    ON.load(Ordering::Acquire)
}

/// At the entry of the title's camera selector: the view mode at `mode`
/// is made first person while the option wants it, and the title's own again
/// once it does not.
///
/// # Safety
/// `mode` is the title's view mode, readable and writable, on the thread
/// that selects the camera.
pub unsafe fn selecting(mode: *mut u32) {
    // SAFETY: the caller's view mode.
    unsafe { selecting_in(mode, crate::vehicle::seat) }
}

unsafe fn selecting_in(mode: *mut u32, seat: impl FnOnce() -> Seat) {
    let on = match view() {
        View::Off | View::Everywhere => on(),
        view => {
            let on = view.wants(seat);
            show(on);
            on
        }
    };
    // SAFETY: the caller's view mode.
    let now = unsafe { mode.read_unaligned() };
    if on {
        if now != FIRST_PERSON {
            if !HELD.swap(true, Ordering::Relaxed) {
                SAVED.store(now, Ordering::Relaxed);
            }
            // SAFETY: as above.
            unsafe { mode.write_unaligned(FIRST_PERSON) };
        }
    } else if HELD.swap(false, Ordering::Relaxed) {
        // SAFETY: as above.
        unsafe { mode.write_unaligned(SAVED.load(Ordering::Relaxed)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_first_person_and_gives_the_titles_mode_back() {
        let mut mode = 1u32;
        let mut select = |seat| {
            // SAFETY: a u32 of the test's own.
            unsafe { selecting_in(&mut mode, || seat) };
            (mode, on())
        };
        assert_eq!(select(Seat::None), (1, false));
        set(View::Everywhere);
        for seat in [Seat::None, Seat::Driver, Seat::AircraftPilot] {
            assert_eq!(select(seat), (FIRST_PERSON, true));
        }
        set(View::Off);
        assert_eq!(select(Seat::Driver), (1, false));

        set(View::Vehicles);
        for _ in 0..2 {
            assert_eq!(select(Seat::None), (1, false));
            for seat in [Seat::Driver, Seat::BoatDriver, Seat::AircraftPilot, Seat::Passenger] {
                assert_eq!(select(seat), (FIRST_PERSON, true));
            }
        }
        set(View::Off);
        assert_eq!(select(Seat::Driver), (1, false));
    }

    #[test]
    fn the_options_values_are_the_views() {
        for (value, view) in [
            (None, View::Off),
            (Some(0.0), View::Off),
            (Some(1.0), View::Everywhere),
            (Some(2.0), View::Vehicles),
        ] {
            assert_eq!(View::from_value(value), view);
        }
    }
}
