//! The title scales its own effects. At zero it can still submit nonzero
//! GameInput levels, trigger effects and PadHaptics audio. Mute all three,
//! without applying a second gain curve at any other slider position.
use std::sync::atomic::{AtomicU32, Ordering};

use super::{haptics, playstation, xbox_haptics};

// Even generations are audible. Invalidate requests on each edge so even
// a mute/unmute between worker ticks cannot replay a held effect.
static GENERATION: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Feedback(u32);

impl Feedback {
    pub(super) fn current() -> Self {
        Self(GENERATION.load(Ordering::Acquire))
    }

    pub(super) fn enabled(self) -> bool {
        self.0 & 1 == 0
    }

    pub(super) fn allows(self) -> bool {
        self.enabled() && self == Self::current()
    }

    fn with_strength(self, strength: u32) -> Self {
        if strength <= 10 && (strength != 0) != self.enabled() {
            Self(self.0.wrapping_add(1))
        } else {
            self
        }
    }

    pub(super) fn rumble(self, levels: [f32; 4]) -> Motors {
        let [low, high, left, right] =
            levels.map(|level| (level.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16);
        Motors {
            triggers: (left, right),
            ..self.motors(low, high)
        }
    }

    pub(super) fn motors(self, low: u16, high: u16) -> Motors {
        self.motors_4(low, high, 0, 0)
    }

    pub(super) fn motors_4(self, low: u16, high: u16, left: u16, right: u16) -> Motors {
        if !self.enabled() {
            return Motors::default();
        }
        Motors {
            generation: Some(self),
            body: (low, high),
            triggers: (left, right),
        }
    }
}

/// Only the title's settings manager publishes this value. Hardware I/O
/// stays on the output threads, even when the title stops issuing requests.
pub(crate) fn set_feedback_strength(strength: u32) {
    let previous = Feedback::current();
    let next = previous.with_strength(strength);
    if previous != next {
        GENERATION.store(next.0, Ordering::Release);
        if !next.enabled() {
            playstation::clear_triggers();
            haptics::clear_pending();
            xbox_haptics::clear();
        }
        tracing::info!(
            strength,
            muted = !next.enabled(),
            "controller feedback: applied in-game Vibration & Haptics Strength"
        );
    }
}

/// Latest motor request. Only an empty mailbox lacks a generation.
/// An explicit stop still has one, even with all four levels at zero.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Motors {
    generation: Option<Feedback>,
    body: (u16, u16),
    triggers: (u16, u16),
}

impl Motors {
    pub(super) fn speeds(self) -> (u16, u16) {
        self.at(Feedback::current()).body
    }

    pub(super) fn triggers(self) -> (u16, u16) {
        self.at(Feedback::current()).triggers
    }

    pub(super) fn has_generation(self) -> bool {
        self.generation.is_some()
    }

    fn at(self, now: Feedback) -> Self {
        if now.enabled() && self.generation == Some(now) {
            self
        } else {
            Self::default()
        }
    }

    pub(super) fn needs_send(self, previous: &mut Feedback, now: Feedback) -> bool {
        let changed = *previous != now;
        *previous = now;
        changed || self.generation.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonzero_strength_preserves_title_levels_and_invalid_values_do_nothing() {
        let initial = Feedback::default();
        let request = initial.motors(0x9876, 0xabcd);
        for strength in 1..=10 {
            assert_eq!(
                request.at(initial.with_strength(strength)).body,
                (0x9876, 0xabcd)
            );
        }
        let muted = initial.with_strength(0);
        assert_eq!(muted.with_strength(0), muted);
        assert_eq!(muted.with_strength(11), muted);
        assert_eq!(initial.with_strength(u32::MAX), initial);
    }

    #[test]
    fn queued_and_held_requests_cannot_replay_after_mute() {
        let initial = Feedback::default();
        let request = initial.motors(1, u16::MAX);
        let muted = initial.with_strength(0);
        let resumed = muted.with_strength(1);
        assert_eq!(request.at(muted).body, (0, 0));
        assert_eq!(request.at(resumed).body, (0, 0));
        assert_eq!(muted.motors(1, 1).at(resumed).body, (0, 0));
        assert_eq!(resumed.motors(1, 2).at(resumed).body, (1, 2));
    }

    #[test]
    fn trigger_only_requests_survive_until_mute_and_never_replay() {
        let initial = Feedback::default();
        let mut previous = initial;
        let request = initial.rumble([0.0, 0.0, 1.0, 0.5]);
        assert_ne!(request, initial.rumble([0.0; 4]));
        assert_eq!(request.at(initial).body, (0, 0));
        assert!(request.needs_send(&mut previous, initial));
        assert_eq!(request.at(initial).triggers, (u16::MAX, 32767));
        let muted = initial.with_strength(0);
        assert_eq!(request.at(muted).triggers, (0, 0));
        assert_eq!(request.at(muted.with_strength(5)).triggers, (0, 0));
    }

    #[test]
    fn worker_sends_one_stop_even_without_another_title_request() {
        let mut seen = Feedback::default();
        let muted = seen.with_strength(0);
        let empty = Motors::default();
        assert!(empty.needs_send(&mut seen, muted));
        assert_eq!(empty.at(muted).body, (0, 0));
        assert!(!empty.needs_send(&mut seen, muted));
        let resumed = muted.with_strength(10);
        assert!(empty.needs_send(&mut seen, resumed));
        assert!(resumed.motors(0, 0).needs_send(&mut seen, resumed));
    }
}
