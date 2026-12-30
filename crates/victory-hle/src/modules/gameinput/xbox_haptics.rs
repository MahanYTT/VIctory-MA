//! Advanced Xbox controller haptics (`VICTORY_XBOX_HAPTICS`, default on for
//! Xbox / XInput pads; `VICTORY_XBOX_HAPTICS_GAIN`, default `1.0`).
//!
//! Even though the Xbox Series X|S build mixes rich tactile audio into its
//! `PadHaptics` software submix (`0x4e5_9960`, 48 kHz stereo, 256-sample
//! frames) and constructs per-trigger effect objects (`0xc16250`, plus the
//! vehicle throttle notch at `0xd1_ab6a`), the console build leaves
//! `PadHaptics` unconnected and only PlayStation DualSense paths previously
//! consumed those two streams.
//!
//! This module unlocks both unused streams for Xbox One / Xbox Series X|S /
//! Elite controllers' four physical ERM motors (left heavy body, right light
//! body, left impulse trigger, right impulse trigger) without touching
//! PlayStation controllers:
//!
//! 1. **`PadHaptics` 2-band stereo DSP (`ingest_audio`)**: splits each 5.33 ms
//!    stereo frame around 115 Hz into low-frequency body weight (`left_motor`),
//!    mid/high-frequency texture + transient punch (`right_motor`), and
//!    directional stereo crisp transients (`left_trigger`, `right_trigger`),
//!    with a noise gate, soft `tanh` compression, and ERM rotor kick-start
//!    compensation so subtle footsteps, road grain, rain, and reload ticks are
//!    actually felt instead of stalling below the motor's dead-band.
//! 2. **Title trigger-effect synthesis (`set_trigger_effect` + live trigger
//!    positions)**: translates the title's `Weapon` break points, `Feedback` /
//!    `MultiFeedback` / `Slope` curves (including heavy braking and the 70% R2
//!    vehicle throttle notch), and `Vibration` / `MultiVibration` effects into
//!    position-aware impulse-trigger sensations (tension hum, crisp mechanical
//!    trigger-break snaps, threshold detent clicks, and pulsed vibrations).
//! 3. **Perceptual 4-motor blending (`blend`)**: combines synthesized haptics
//!    with the title's native 4-motor `GameInput::SetRumble` via
//!    `max(a, b) + 0.25 * min(a, b)` so title rumble stays full-fidelity while
//!    fine-grained haptics layer cleanly without clipping into flat mush.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Instant;

use super::feedback::{Feedback, Motors};
use super::ps5_trigger::Trigger;

/// `VICTORY_XBOX_HAPTICS` mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    /// Native 4-motor `SetRumble` only (no `PadHaptics` or trigger-effect synth).
    Off,
    /// `PadHaptics` stereo 4-motor DSP only.
    AudioOnly,
    /// Title trigger-effect objects + vehicle notch synthesis only.
    TriggersOnly,
    /// Full advanced Xbox haptics: `PadHaptics` DSP + trigger-effect synthesis.
    Full,
}

impl Mode {
    pub(super) fn wants_audio(self) -> bool {
        matches!(self, Self::Full | Self::AudioOnly)
    }

    pub(super) fn wants_triggers(self) -> bool {
        matches!(self, Self::Full | Self::TriggersOnly)
    }
}

fn parse_mode(raw: Option<&str>) -> Mode {
    let Some(val) = raw.map(str::trim) else {
        return Mode::Full;
    };
    if val.is_empty() {
        return Mode::Full;
    }
    if val == "0"
        || val.eq_ignore_ascii_case("off")
        || val.eq_ignore_ascii_case("false")
        || val.eq_ignore_ascii_case("no")
        || val.eq_ignore_ascii_case("native")
    {
        return Mode::Off;
    }
    if val.eq_ignore_ascii_case("audio") || val.eq_ignore_ascii_case("padhaptics") {
        return Mode::AudioOnly;
    }
    if val.eq_ignore_ascii_case("triggers") || val.eq_ignore_ascii_case("trigger") {
        return Mode::TriggersOnly;
    }
    Mode::Full
}

fn mode() -> Mode {
    static MODE: LazyLock<Mode> = LazyLock::new(|| {
        parse_mode(std::env::var("VICTORY_XBOX_HAPTICS").ok().as_deref())
    });
    *MODE
}

const DEFAULT_GAIN: f32 = 1.0;
const GAIN_RANGE: std::ops::RangeInclusive<f32> = 0.0..=2.5;

fn parse_gain(raw: Option<&str>) -> f32 {
    let parsed = raw
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|g| g.is_finite());
    match parsed {
        Some(g) => g.clamp(*GAIN_RANGE.start(), *GAIN_RANGE.end()),
        None => DEFAULT_GAIN,
    }
}

fn gain() -> f32 {
    static GAIN: LazyLock<f32> = LazyLock::new(|| {
        parse_gain(std::env::var("VICTORY_XBOX_HAPTICS_GAIN").ok().as_deref())
    });
    *GAIN
}

/// Whether the `PadHaptics` mixer hook should be installed for Xbox controllers.
pub(super) fn wants_audio() -> bool {
    mode().wants_audio() && gain() > 0.0
}

/// Whether the title's trigger-effect hook (`apply_hook` + `vehicle_notch`)
/// should be installed for Xbox controllers.
pub(super) fn wants_triggers() -> bool {
    mode().wants_triggers() && gain() > 0.0
}

/// Dynamic runtime gate: `true` while at least one non-PlayStation host pad is
/// an active motor target (updated by `Hub::poll`). Keeps zero DSP overhead
/// while playing with M&K or a PlayStation controller.
static HOST_XBOX_ACTIVE: AtomicBool = AtomicBool::new(false);
static STOPPING: AtomicBool = AtomicBool::new(false);

pub(super) fn set_host_xbox_active(active: bool) -> bool {
    HOST_XBOX_ACTIVE.swap(active, Ordering::AcqRel) != active
}

pub(super) fn audio_active() -> bool {
    !STOPPING.load(Ordering::Acquire)
        && wants_audio()
        && HOST_XBOX_ACTIVE.load(Ordering::Acquire)
}

pub(super) fn triggers_active() -> bool {
    !STOPPING.load(Ordering::Acquire)
        && wants_triggers()
        && HOST_XBOX_ACTIVE.load(Ordering::Acquire)
}

/// Packed `(left_trigger_u16 << 16) | right_trigger_u16` physical host pad
/// trigger positions, written by `Hub::poll` and read lock-free by the rumble
/// thread.
static TRIGGER_POSITIONS: AtomicU32 = AtomicU32::new(0);

pub(super) fn update_trigger_positions(left: f32, right: f32) {
    let l = (left.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u32;
    let r = (right.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u32;
    TRIGGER_POSITIONS.store((l << 16) | r, Ordering::Relaxed);
}

fn read_trigger_positions() -> (f32, f32) {
    let packed = TRIGGER_POSITIONS.load(Ordering::Relaxed);
    let l = f32::from((packed >> 16) as u16) / f32::from(u16::MAX);
    let r = f32::from((packed & 0xFFFF) as u16) / f32::from(u16::MAX);
    (l, r)
}

static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

fn now_us() -> u64 {
    EPOCH.elapsed().as_micros() as u64
}

/// One-pole low-pass coefficient for `fc = 115 Hz` at `fs = 48_000 Hz`:
/// `1 - exp(-2 * pi * 115 / 48000)`.
const LP_ALPHA: f32 = 0.014_941;
/// Sub-threshold mixer noise floor gate (post-gain).
const AUDIO_GATE: f32 = 0.022;
/// Minimum ERM duty cycle for non-zero synthesized tactile cues so rotors
/// reliably spin up rather than stalling in their dead-band.
const BODY_MIN_SPIN: f32 = 0.08;
const TRIGGER_MIN_SPIN: f32 = 0.07;
/// If `PadHaptics` produces no mixer frames for this long, decay smoothly to 0.
const AUDIO_STALE_US: u64 = 16_000;

/// Real-time 2-band stereo crossover + transient envelope extractor for
/// `PadHaptics` (256 samples/frame at 48 kHz = 5.33 ms).
#[derive(Default)]
struct AudioDsp {
    lp_l: f32,
    lp_r: f32,
    slow_l: f32,
    slow_r: f32,
    env: [f32; 4],
}

impl AudioDsp {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn process(&mut self, left: &[f32], right: &[f32], gain: f32) -> [u16; 4] {
        let n = left.len().min(right.len());
        if n == 0 || gain <= 0.0 {
            return [0; 4];
        }
        let mut sum_lp_l2 = 0.0f32;
        let mut sum_lp_r2 = 0.0f32;
        let mut sum_hp_l2 = 0.0f32;
        let mut sum_hp_r2 = 0.0f32;
        let mut low_peak = 0.0f32;
        let mut hp_l_peak = 0.0f32;
        let mut hp_r_peak = 0.0f32;

        for (&l_raw, &r_raw) in left[..n].iter().zip(&right[..n]) {
            let l = if l_raw.is_finite() { l_raw } else { 0.0 };
            let r = if r_raw.is_finite() { r_raw } else { 0.0 };
            self.lp_l += LP_ALPHA * (l - self.lp_l);
            self.lp_r += LP_ALPHA * (r - self.lp_r);
            let hp_l = l - self.lp_l;
            let hp_r = r - self.lp_r;

            sum_lp_l2 += self.lp_l * self.lp_l;
            sum_lp_r2 += self.lp_r * self.lp_r;
            sum_hp_l2 += hp_l * hp_l;
            sum_hp_r2 += hp_r * hp_r;

            low_peak = low_peak.max(self.lp_l.abs()).max(self.lp_r.abs());
            hp_l_peak = hp_l_peak.max(hp_l.abs());
            hp_r_peak = hp_r_peak.max(hp_r.abs());
        }

        let inv_n = 1.0 / n as f32;
        let low_l_rms = (sum_lp_l2 * inv_n).sqrt();
        let low_r_rms = (sum_lp_r2 * inv_n).sqrt();
        let low_rms = (0.5 * (sum_lp_l2 + sum_lp_r2) * inv_n).sqrt();
        let high_l_rms = (sum_hp_l2 * inv_n).sqrt();
        let high_r_rms = (sum_hp_r2 * inv_n).sqrt();

        // Fast onset minus slow reference highlights sharp impacts/gunshots/ticks
        // without turning steady background rumble into constant buzz.
        let trans_l = (hp_l_peak - self.slow_l).max(0.0);
        let trans_r = (hp_r_peak - self.slow_r).max(0.0);
        self.slow_l = self.slow_l * 0.82 + hp_l_peak * 0.18;
        self.slow_r = self.slow_r * 0.82 + hp_r_peak * 0.18;

        let raw_low = low_rms * 1.65 + low_peak * 0.35;
        let raw_high = 0.5 * (high_l_rms + high_r_rms) * 1.55 + 0.5 * (trans_l + trans_r) * 0.85;
        let raw_lt = high_l_rms * 1.20 + trans_l * 1.05 + low_l_rms * 0.25;
        let raw_rt = high_r_rms * 1.20 + trans_r * 1.05 + low_r_rms * 0.25;

        let targets = [
            shape_motor(raw_low, gain, AUDIO_GATE, BODY_MIN_SPIN),
            shape_motor(raw_high, gain, AUDIO_GATE, BODY_MIN_SPIN),
            shape_motor(raw_lt, gain, AUDIO_GATE, TRIGGER_MIN_SPIN),
            shape_motor(raw_rt, gain, AUDIO_GATE, TRIGGER_MIN_SPIN),
        ];

        // Per-motor attack/release tuned to physical Xbox Series X|S ERM inertia.
        const ATTACK: [f32; 4] = [0.48, 0.62, 0.72, 0.72];
        const RELEASE: [f32; 4] = [0.15, 0.24, 0.30, 0.30];

        let mut out = [0u16; 4];
        for i in 0..4 {
            let alpha = if targets[i] >= self.env[i] {
                ATTACK[i]
            } else {
                RELEASE[i]
            };
            let next = self.env[i] + alpha * (targets[i] - self.env[i]);
            self.env[i] = if next < 0.015 && targets[i] == 0.0 {
                0.0
            } else {
                next.clamp(0.0, 1.0)
            };
            out[i] = to_u16(self.env[i]);
        }
        out
    }
}

fn shape_motor(raw: f32, gain: f32, gate: f32, min_spin: f32) -> f32 {
    let x = raw * gain;
    if !x.is_finite() || x <= gate {
        return 0.0;
    }
    let normalized = (x - gate) / (1.0 - gate);
    let compressed = (normalized * 1.45).tanh();
    (min_spin + compressed * (1.0 - min_spin)).clamp(0.0, 1.0)
}

fn to_u16(level: f32) -> u16 {
    (level.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16
}

fn pack_u16x4(v: [u16; 4]) -> u64 {
    u64::from(v[0])
        | (u64::from(v[1]) << 16)
        | (u64::from(v[2]) << 32)
        | (u64::from(v[3]) << 48)
}

fn unpack_u16x4(bits: u64) -> [u16; 4] {
    [
        (bits & 0xFFFF) as u16,
        ((bits >> 16) & 0xFFFF) as u16,
        ((bits >> 32) & 0xFFFF) as u16,
        ((bits >> 48) & 0xFFFF) as u16,
    ]
}

static AUDIO_DSP: Mutex<AudioDsp> = Mutex::new(AudioDsp {
    lp_l: 0.0,
    lp_r: 0.0,
    slow_l: 0.0,
    slow_r: 0.0,
    env: [0.0; 4],
});
/// Published lock-free 4-motor audio snapshot (`[low, high, lt, rt]`).
static AUDIO_MOTORS: AtomicU64 = AtomicU64::new(0);
/// Timestamp (`now_us()`) of the last ingested `PadHaptics` frame.
static AUDIO_STAMP_US: AtomicU64 = AtomicU64::new(0);
/// Feedback generation that produced `AUDIO_MOTORS`.
static AUDIO_FEEDBACK: Mutex<Option<Feedback>> = Mutex::new(None);

/// Feeds one 256-sample stereo `PadHaptics` mixer frame into the Xbox 4-motor
/// DSP synthesizer. Runs on the title's audio mixer thread; never blocks on I/O.
pub(super) fn ingest_audio(feedback: Feedback, left: &[f32], right: &[f32]) {
    if !audio_active() || !feedback.allows() {
        return;
    }
    let out = {
        let mut dsp = AUDIO_DSP.lock().unwrap_or_else(PoisonError::into_inner);
        dsp.process(left, right, gain())
    };
    if !feedback.allows() {
        return;
    }
    AUDIO_MOTORS.store(pack_u16x4(out), Ordering::Release);
    AUDIO_STAMP_US.store(now_us(), Ordering::Release);
    *AUDIO_FEEDBACK.lock().unwrap_or_else(PoisonError::into_inner) = Some(feedback);
}

#[derive(Clone, Copy, Debug)]
struct TriggerSlot {
    effect: Trigger,
    feedback: Option<Feedback>,
}

impl Default for TriggerSlot {
    fn default() -> Self {
        Self {
            effect: Trigger::Off,
            feedback: None,
        }
    }
}

static TRIGGER_EFFECTS: Mutex<[TriggerSlot; 2]> = Mutex::new([
    TriggerSlot {
        effect: Trigger::Off,
        feedback: None,
    },
    TriggerSlot {
        effect: Trigger::Off,
        feedback: None,
    },
]);

/// Stores a title-built trigger effect (`is_right = false` for LT/target 2,
/// `true` for RT/target 3) captured from `pad::ApplyEffects`.
pub(super) fn set_trigger_effect(feedback: Feedback, is_right: bool, effect: Trigger) {
    if STOPPING.load(Ordering::Acquire) || !wants_triggers() || !feedback.allows() {
        return;
    }
    let mut slots = TRIGGER_EFFECTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if !feedback.allows() {
        return;
    }
    slots[usize::from(is_right)] = TriggerSlot {
        effect,
        feedback: Some(feedback),
    };
}

/// Clears all queued Xbox haptics state immediately (called on in-game mute and
/// shutdown).
pub(super) fn clear() {
    AUDIO_MOTORS.store(0, Ordering::Release);
    AUDIO_STAMP_US.store(0, Ordering::Release);
    *AUDIO_FEEDBACK.lock().unwrap_or_else(PoisonError::into_inner) = None;
    AUDIO_DSP
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reset();
    *TRIGGER_EFFECTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = [TriggerSlot::default(); 2];
}

/// Signals process exit so no new Xbox haptics frames or trigger effects are
/// published during teardown.
pub(super) fn stop() {
    STOPPING.store(true, Ordering::Release);
    HOST_XBOX_ACTIVE.store(false, Ordering::Release);
    clear();
}

/// Per-trigger tactile state owned exclusively by the `gameinput: rumble`
/// thread (125 Hz / 8 ms).
#[derive(Clone, Copy, Debug)]
struct TriggerTactile {
    prev_pos: f32,
    prev_zone_strength: u8,
    weapon_armed: bool,
    burst_start_ms: u64,
    burst_end_ms: u64,
    burst_level: f32,
    last_effect: Trigger,
}

impl Default for TriggerTactile {
    fn default() -> Self {
        Self {
            prev_pos: 0.0,
            prev_zone_strength: 0,
            weapon_armed: true,
            burst_start_ms: 0,
            burst_end_ms: 0,
            burst_level: 0.0,
            last_effect: Trigger::Off,
        }
    }
}

impl TriggerTactile {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn fire_burst(&mut self, now_ms: u64, duration_ms: u64, level: f32) {
        if level >= self.active_burst(now_ms) {
            self.burst_start_ms = now_ms;
            self.burst_end_ms = now_ms.saturating_add(duration_ms);
            self.burst_level = level.clamp(0.0, 1.0);
        }
    }

    fn active_burst(&self, now_ms: u64) -> f32 {
        if now_ms >= self.burst_end_ms || self.burst_end_ms <= self.burst_start_ms {
            return 0.0;
        }
        let rem = (self.burst_end_ms - now_ms) as f32;
        let dur = (self.burst_end_ms - self.burst_start_ms) as f32;
        self.burst_level * (rem / dur)
    }

    /// Evaluates one trigger's tactile motor intensity (`0.0..=1.0`) from the
    /// active title `Trigger` effect and live analog pull `pos` (`0.0..=1.0`).
    fn step(&mut self, effect: Trigger, pos: f32, now_ms: u64, gain: f32) -> f32 {
        let pos = if pos.is_finite() { pos.clamp(0.0, 1.0) } else { 0.0 };
        if effect != self.last_effect {
            self.last_effect = effect;
            self.prev_zone_strength = 0;
            if matches!(effect, Trigger::Off) {
                self.weapon_armed = true;
            }
        }
        let zone = ((pos * 10.0).floor() as usize).min(9) as u8;
        let delta = (pos - self.prev_pos).abs();
        self.prev_pos = pos;

        if gain <= 0.0 {
            return 0.0;
        }

        let continuous = match effect {
            Trigger::Off => {
                self.weapon_armed = true;
                self.prev_zone_strength = 0;
                0.0
            }
            Trigger::Vibration {
                position,
                amplitude,
                frequency,
            } => {
                if pos >= 0.05 && zone >= position.min(9) && amplitude > 0 && frequency > 0 {
                    vibration_level(amplitude, frequency, now_ms)
                } else {
                    0.0
                }
            }
            Trigger::MultiVibration {
                frequency,
                amplitudes,
            } => {
                let amp = amplitudes[usize::from(zone)];
                if pos >= 0.05 && amp > 0 && frequency > 0 {
                    vibration_level(amp, frequency, now_ms)
                } else {
                    0.0
                }
            }
            Trigger::Weapon {
                start,
                end,
                strength,
            } => {
                let s_zone = start.clamp(2, 7);
                let e_zone = end.clamp(s_zone + 1, 8);
                let start_f = f32::from(s_zone) * 0.1;
                let end_f = f32::from(e_zone) * 0.1;
                let s = f32::from(strength.min(8)) / 8.0;

                if pos < start_f * 0.85 {
                    self.weapon_armed = true;
                }
                if self.weapon_armed && pos >= end_f && strength > 0 {
                    // Crisp mechanical trigger break impulse right under the finger.
                    self.weapon_armed = false;
                    self.fire_burst(now_ms, 48, (0.42 + 0.50 * s).min(0.95));
                }
                if self.weapon_armed && pos >= start_f && pos < end_f && strength > 0 {
                    (0.09 + 0.16 * s + (delta * 2.5).min(0.18)).min(0.45)
                } else {
                    0.0
                }
            }
            Trigger::Feedback { position, strength } => {
                let zs = if pos >= 0.06 && zone >= position.min(9) {
                    strength.min(8)
                } else {
                    0
                };
                self.resistance_step(zs, delta, now_ms)
            }
            Trigger::MultiFeedback(zones) => {
                let zs = if pos >= 0.06 {
                    zones[usize::from(zone)].min(8)
                } else {
                    0
                };
                self.resistance_step(zs, delta, now_ms)
            }
            Trigger::Slope {
                start,
                end,
                start_strength,
                end_strength,
            } => {
                let zs = if pos >= 0.06 {
                    slope_zone_strength(zone, start, end, start_strength, end_strength)
                } else {
                    0
                };
                self.resistance_step(zs, delta, now_ms)
            }
        };

        let burst = self.active_burst(now_ms);
        (continuous.max(burst) * gain).clamp(0.0, 1.0)
    }

    fn resistance_step(&mut self, zone_strength: u8, delta: f32, now_ms: u64) -> f32 {
        let prev = self.prev_zone_strength;
        self.prev_zone_strength = zone_strength;
        if zone_strength == 0 {
            return 0.0;
        }
        let s = f32::from(zone_strength) / 8.0;
        if prev == 0 {
            // Entering a resistance zone (e.g. 70% vehicle throttle notch or brake bite):
            // emit a short tactile detent click.
            self.fire_burst(now_ms, 36, (0.24 + 0.42 * s).min(0.75));
        } else if zone_strength > prev.saturating_add(1) {
            // Steep ramp step (e.g. heavy braking zone escalation).
            self.fire_burst(now_ms, 24, (0.18 + 0.30 * s).min(0.55));
        }
        (0.08 + 0.24 * s + (delta * 2.2).min(0.22)).min(0.58)
    }
}

fn vibration_level(amplitude: u8, frequency: u8, now_ms: u64) -> f32 {
    let amp = f32::from(amplitude.min(8)) / 8.0;
    let base = 0.12 + 0.68 * amp;
    if frequency <= 45 {
        let phase = (now_ms as f32 * 0.001) * f32::from(frequency) * std::f32::consts::TAU;
        base * (0.65 + 0.35 * phase.sin().abs())
    } else {
        base
    }
}

fn slope_zone_strength(
    zone: u8,
    start: u8,
    end: u8,
    start_strength: u8,
    end_strength: u8,
) -> u8 {
    let s = start.min(8);
    let e = end.clamp(s + 1, 9);
    if zone < s {
        return 0;
    }
    if zone >= e {
        return end_strength.min(8);
    }
    let t = f32::from(zone - s) / f32::from(e - s);
    let interp = f32::from(start_strength.min(8))
        + t * (f32::from(end_strength.min(8)) - f32::from(start_strength.min(8)));
    interp.round().clamp(0.0, 8.0) as u8
}

/// Rumble-thread state that produces the 4-motor synthesized Xbox haptic layer
/// at 125 Hz and blends it cleanly with the title's native `SetRumble`.
#[derive(Default)]
pub(super) struct RumbleMixer {
    audio_decay: [f32; 4],
    last_audio_stamp: u64,
    triggers: [TriggerTactile; 2],
}

impl RumbleMixer {
    pub(super) fn reset(&mut self) {
        self.audio_decay = [0.0; 4];
        self.last_audio_stamp = 0;
        self.triggers[0].reset();
        self.triggers[1].reset();
    }

    /// Samples current synthesized Xbox haptics `[low, high, left_trigger, right_trigger]`
    /// for feedback generation `now`. Returns `[0; 4]` when muted, disabled, or idle.
    pub(super) fn sample(&mut self, now: Feedback) -> [u16; 4] {
        if !now.enabled() || STOPPING.load(Ordering::Acquire) || !HOST_XBOX_ACTIVE.load(Ordering::Acquire)
        {
            self.reset();
            return [0; 4];
        }

        let mut out = [0u16; 4];

        // 1. PadHaptics 4-motor audio envelope (with clean idle decay when mixer skips group).
        if wants_audio() {
            let stamp = AUDIO_STAMP_US.load(Ordering::Acquire);
            let valid_gen = *AUDIO_FEEDBACK
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                == Some(now);
            if valid_gen && stamp != 0 {
                let age = now_us().saturating_sub(stamp);
                if stamp != self.last_audio_stamp || age <= AUDIO_STALE_US {
                    self.last_audio_stamp = stamp;
                    let raw = unpack_u16x4(AUDIO_MOTORS.load(Ordering::Acquire));
                    for i in 0..4 {
                        self.audio_decay[i] = f32::from(raw[i]) / f32::from(u16::MAX);
                    }
                    out = raw;
                } else {
                    for i in 0..4 {
                        self.audio_decay[i] *= 0.72;
                        if self.audio_decay[i] < 0.015 {
                            self.audio_decay[i] = 0.0;
                        }
                        out[i] = to_u16(self.audio_decay[i]);
                    }
                }
            } else {
                self.audio_decay = [0.0; 4];
            }
        }

        // 2. Title trigger-effect objects + vehicle notch synthesis on LT/RT.
        if wants_triggers() {
            let (lt_pos, rt_pos) = read_trigger_positions();
            let slots = *TRIGGER_EFFECTS
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let now_ms = now_us() / 1_000;
            let g = gain();
            let pos = [lt_pos, rt_pos];
            for i in 0..2 {
                let effect = if slots[i].feedback == Some(now) {
                    slots[i].effect
                } else {
                    Trigger::Off
                };
                let fx = to_u16(self.triggers[i].step(effect, pos[i], now_ms, g));
                out[2 + i] = blend_channel(out[2 + i], fx);
            }
        }

        out
    }

    /// Blends the title's native 4-motor `base` request with synthesized Xbox
    /// `synth` levels for generation `now`.
    pub(super) fn blend_motors(now: Feedback, base: Motors, synth: [u16; 4]) -> Motors {
        if !now.enabled() {
            return Motors::default();
        }
        let (base_low, base_high) = base.speeds();
        let (base_lt, base_rt) = base.triggers();
        let low = blend_channel(base_low, synth[0]);
        let high = blend_channel(base_high, synth[1]);
        let lt = blend_channel(base_lt, synth[2]);
        let rt = blend_channel(base_rt, synth[3]);
        now.motors_4(low, high, lt, rt)
    }
}

/// Energy-preserving perceptual blend: preserves the stronger signal at 100%
/// while layering 25% of the secondary signal for texture without flat clipping.
pub(super) fn blend_channel(a: u16, b: u16) -> u16 {
    let hi = u32::from(a.max(b));
    let lo = u32::from(a.min(b));
    (hi + lo / 4).min(u32::from(u16::MAX)) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_parsers_handle_modes_and_gain_clamping() {
        assert_eq!(parse_mode(None), Mode::Full);
        assert_eq!(parse_mode(Some("")), Mode::Full);
        assert_eq!(parse_mode(Some("1")), Mode::Full);
        assert_eq!(parse_mode(Some("auto")), Mode::Full);
        assert_eq!(parse_mode(Some("0")), Mode::Off);
        assert_eq!(parse_mode(Some("0 ")), Mode::Off);
        assert_eq!(parse_mode(Some("off")), Mode::Off);
        assert_eq!(parse_mode(Some("native")), Mode::Off);
        assert_eq!(parse_mode(Some("audio")), Mode::AudioOnly);
        assert_eq!(parse_mode(Some("triggers")), Mode::TriggersOnly);

        assert_eq!(parse_gain(None), 1.0);
        assert_eq!(parse_gain(Some("bad")), 1.0);
        assert_eq!(parse_gain(Some("NaN")), 1.0);
        assert_eq!(parse_gain(Some("1.5")), 1.5);
        assert_eq!(parse_gain(Some("-3.0")), 0.0);
        assert_eq!(parse_gain(Some("9.0")), 2.5);
    }

    #[test]
    fn audio_dsp_separates_bass_from_stereo_high_transients() {
        let mut dsp = AudioDsp::default();
        // Silence stays gated at zero.
        let quiet = [0.001f32; 256];
        assert_eq!(dsp.process(&quiet, &quiet, 1.0), [0; 4]);

        // Pure 50 Hz bass sine drives heavy low motor far more than triggers.
        let mut bass = [0.0f32; 256];
        for (i, s) in bass.iter_mut().enumerate() {
            let t = i as f32 / 48_000.0;
            *s = (t * 50.0 * std::f32::consts::TAU).sin() * 0.45;
        }
        let mut out_bass = [0u16; 4];
        for _ in 0..8 {
            out_bass = dsp.process(&bass, &bass, 1.0);
        }
        assert!(
            out_bass[0] > out_bass[2] && out_bass[0] > 15_000,
            "bass should dominate low body motor: {out_bass:?}"
        );

        // High-frequency right-only transient drives high body + right trigger strongly,
        // leaving left trigger silent.
        dsp.reset();
        let silence = [0.0f32; 256];
        let mut right_snap = [0.0f32; 256];
        for (i, s) in right_snap.iter_mut().enumerate() {
            let t = i as f32 / 48_000.0;
            *s = (t * 600.0 * std::f32::consts::TAU).sin() * 0.55;
        }
        let out_snap = dsp.process(&silence, &right_snap, 1.0);
        assert_eq!(out_snap[2], 0, "left trigger must stay silent on right-only transient");
        assert!(
            out_snap[3] > 20_000 && out_snap[1] > 15_000,
            "right transient should kick right trigger and high body motor: {out_snap:?}"
        );
    }

    #[test]
    fn weapon_trigger_fires_break_snap_once_and_rearms_on_release() {
        let mut t = TriggerTactile::default();
        let rifle = Trigger::Weapon {
            start: 2,
            end: 6,
            strength: 8,
        };
        // Resting finger: silent.
        assert_eq!(t.step(rifle, 0.0, 0, 1.0), 0.0);
        // Pulling into the resistance wall [0.2..0.6]: subtle tension hum.
        let wall = t.step(rifle, 0.35, 8, 1.0);
        assert!(wall > 0.15 && wall < 0.5, "expected subtle wall tension, got {wall}");
        // Crossing break point >= 0.6: crisp high-intensity break snap.
        let snap = t.step(rifle, 0.65, 16, 1.0);
        assert!(snap > 0.85, "expected strong weapon break snap, got {snap}");
        // Holding pulled past burst duration (~48 ms): drops back to quiet.
        let held = t.step(rifle, 0.80, 100, 1.0);
        assert_eq!(held, 0.0, "weapon trigger should settle after break");
        // Releasing below start*0.85 re-arms for the next shot.
        assert_eq!(t.step(rifle, 0.05, 120, 1.0), 0.0);
        let second_snap = t.step(rifle, 0.70, 136, 1.0);
        assert!(second_snap > 0.85, "re-armed weapon should snap again, got {second_snap}");
    }

    #[test]
    fn multi_feedback_notch_emits_detent_click_on_zone_entry() {
        let mut t = TriggerTactile::default();
        // Simulated 70% vehicle throttle notch (zones 7..9 active).
        let notch = Trigger::MultiFeedback([0, 0, 0, 0, 0, 0, 0, 6, 4, 2]);
        assert_eq!(t.step(notch, 0.40, 0, 1.0), 0.0);
        let entry = t.step(notch, 0.72, 8, 1.0);
        let steady = t.step(notch, 0.72, 80, 1.0);
        assert!(
            entry > steady + 0.2,
            "entering notch should produce a stronger detent click ({entry}) than steady hold ({steady})"
        );
        assert!(steady > 0.15, "holding inside active resistance zone should retain tactile weight");
        assert_eq!(t.step(notch, 0.10, 100, 1.0), 0.0);
    }

    #[test]
    fn perceptual_blend_preserves_peaks_without_hard_clipping() {
        assert_eq!(blend_channel(0, 20_000), 20_000);
        assert_eq!(blend_channel(30_000, 0), 30_000);
        assert_eq!(blend_channel(40_000, 20_000), 45_000);
        assert_eq!(blend_channel(u16::MAX, u16::MAX), u16::MAX);
    }

    #[test]
    fn u16x4_packing_round_trips_all_four_motors() {
        let v = [1234, 56789, 42, u16::MAX];
        assert_eq!(unpack_u16x4(pack_u16x4(v)), v);
    }
}
