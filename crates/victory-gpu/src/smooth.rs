//! Host present smoothing (`VICTORY_PRESENT_SMOOTH=<fraction>`, default `0.9`; `0` off):
//! holds each host present until at least that fraction of the recent mean
//! interval has passed since the last one returned, dampening frame-time spikes
//! after slow frames.
//!
//! Ported from ProjectLeonida/mandy (`bd06eb90`, after kylepelham/El1xr `pacing.rs`, GPL-3.0-or-later).

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const DEFAULT: f64 = 0.9;
const WEIGHT: f64 = 0.1;
const MAX_US: f64 = 100_000.0;

fn parse(value: Option<&str>) -> Option<f64> {
    let Some(f) = value.and_then(|v| v.trim().parse::<f64>().ok()).filter(|f| f.is_finite()) else {
        return Some(DEFAULT);
    };
    (f > 0.0).then(|| if f == 1.0 { DEFAULT } else { f.clamp(0.1, 1.0) })
}

fn asked() -> Option<f64> {
    static ASKED: OnceLock<Option<f64>> = OnceLock::new();
    *ASKED.get_or_init(|| {
        let asked = parse(std::env::var("VICTORY_PRESENT_SMOOTH").ok().as_deref());
        tracing::info!(fraction = ?asked, "presents held to a fraction of the recent mean interval (VICTORY_PRESENT_SMOOTH; 0: none)");
        asked
    })
}

fn fraction() -> Option<f64> {
    #[cfg(all(windows, feature = "diagnostics"))]
    if let Some(on) = crate::ab::pick("VICTORY_PRESENT_SMOOTH") {
        return on.then(|| asked().unwrap_or(DEFAULT));
    }
    asked()
}

struct Pace {
    last: Option<Instant>,
    mean_us: f64,
}

static PACE: Mutex<Pace> = Mutex::new(Pace { last: None, mean_us: 0.0 });

fn next_mean(mean_us: f64, us: f64) -> f64 {
    let prev = if mean_us.is_finite() && mean_us >= 0.0 { mean_us } else { 0.0 };
    if !us.is_finite() || us < 0.0 {
        return prev;
    }
    let us = us.min(MAX_US);
    if prev == 0.0 { us } else { prev + WEIGHT * (us - prev) }
}

fn hold_for(fraction: f64, mean_us: f64, since: Duration) -> Duration {
    let target = mean_us * fraction;
    if !target.is_finite() || target <= 0.0 {
        return Duration::ZERO;
    }
    Duration::from_micros(target.min(MAX_US) as u64).saturating_sub(since)
}

pub(crate) fn hold() -> Duration {
    let Some(fraction) = fraction() else { return Duration::ZERO };
    let (last, mean_us) = {
        let p = PACE.lock().unwrap_or_else(|e| e.into_inner());
        (p.last, p.mean_us)
    };
    let Some(last) = last else { return Duration::ZERO };
    let wait = hold_for(fraction, mean_us, last.elapsed());
    if !wait.is_zero() {
        std::thread::sleep(wait);
    }
    wait
}

pub(crate) fn presented() {
    let now = Instant::now();
    let mut p = PACE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(last) = p.last {
        p.mean_us = next_mean(p.mean_us, now.duration_since(last).as_micros() as f64);
    }
    p.last = Some(now);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presents_are_held_to_a_fraction_of_the_running_mean() {
        assert_eq!(parse(None), Some(DEFAULT));
        assert_eq!(parse(Some("")), Some(DEFAULT));
        assert_eq!(parse(Some("x")), Some(DEFAULT));
        assert_eq!(parse(Some("0")), None);
        assert_eq!(parse(Some("-1")), None);
        assert_eq!(parse(Some("1")), Some(DEFAULT));
        assert_eq!(parse(Some("0.8")), Some(0.8));
        assert_eq!(parse(Some("3")), Some(1.0));
        assert_eq!(next_mean(0.0, 70_000.0), 70_000.0);
        assert_eq!(next_mean(70_000.0, 80_000.0), 71_000.0);
        assert_eq!(next_mean(70_000.0, 900_000.0), 73_000.0);
        assert_eq!(hold_for(0.9, 70_000.0, Duration::from_millis(50)), Duration::from_millis(13));
        assert_eq!(hold_for(0.9, 70_000.0, Duration::from_millis(70)), Duration::ZERO);
    }

    #[test]
    fn non_finite_and_negative_intervals_do_not_corrupt_pacing() {
        assert_eq!(next_mean(50_000.0, f64::NAN), 50_000.0);
        assert_eq!(next_mean(50_000.0, f64::INFINITY), 50_000.0);
        assert_eq!(next_mean(50_000.0, -5_000.0), 50_000.0);
        assert_eq!(next_mean(f64::NAN, 20_000.0), 20_000.0);
        assert_eq!(hold_for(0.9, f64::NAN, Duration::ZERO), Duration::ZERO);
        assert_eq!(hold_for(0.9, f64::INFINITY, Duration::ZERO), Duration::ZERO);
        assert_eq!(hold_for(0.9, -1000.0, Duration::ZERO), Duration::ZERO);
        assert_eq!(hold_for(2.0, MAX_US, Duration::ZERO), Duration::from_micros(MAX_US as u64));
    }
}
