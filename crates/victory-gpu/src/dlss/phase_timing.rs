//! Opt-in wall time for the DLSS dispatch, not GPU completion time.
use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};

const LINE_LIMIT: u32 = 64;
const SLOW: Duration = Duration::from_millis(20);
static LINES: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy)]
pub(super) enum Phase {
    Guides,
    NgxLock,
    CreateSetup,
    Create,
    MemoryProbe,
    EvaluateSetup,
    Evaluate,
    StandbySr,
    Release,
}

const PHASES: usize = Phase::Release as usize + 1;

pub(super) struct Timing {
    created: Instant,
    started: Instant,
    phases: [Cell<Duration>; PHASES],
}

pub(super) struct Report {
    pub(super) context_to_dispatch_us: Option<u64>,
    pub(super) total_us: u64,
    phases: [u64; PHASES],
}

impl Report {
    pub(super) fn us(&self, phase: Phase) -> u64 {
        self.phases[phase as usize]
    }
}

fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

fn claim_line(lines: &AtomicU32, first_dispatch: bool, elapsed: Duration) -> bool {
    if !first_dispatch && elapsed < SLOW {
        return false;
    }
    let mut used = lines.load(Relaxed);
    while used < LINE_LIMIT {
        match lines.compare_exchange_weak(used, used + 1, Relaxed, Relaxed) {
            Ok(_) => return true,
            Err(current) => used = current,
        }
    }
    false
}

/// No clock reads when disabled or after all log slots have been consumed.
pub(super) fn context_created() -> Option<Instant> {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    if !*ENABLED.get_or_init(|| {
        std::env::var("VICTORY_DLSS_PHASE_TIMING").is_ok_and(|val| {
            matches!(
                val.trim().to_ascii_lowercase().as_str(),
                "1" | "on" | "true" | "yes"
            )
        })
    }) || LINES.load(Relaxed) >= LINE_LIMIT
    {
        return None;
    }
    Some(Instant::now())
}

impl Timing {
    pub(super) fn start(created: Option<Instant>) -> Option<Self> {
        let created = created?;
        if LINES.load(Relaxed) >= LINE_LIMIT {
            return None;
        }
        Some(Self::at(created, Instant::now()))
    }

    fn at(created: Instant, started: Instant) -> Self {
        Self {
            created,
            started,
            phases: [const { Cell::new(Duration::ZERO) }; PHASES],
        }
    }

    fn add(&self, phase: Phase, before: Instant, after: Instant) {
        let sum = &self.phases[phase as usize];
        sum.set(
            sum.get()
                .saturating_add(after.saturating_duration_since(before)),
        );
    }

    pub(super) fn report(&self, first_dispatch: bool) -> Option<Report> {
        self.report_at(first_dispatch, Instant::now(), &LINES)
    }

    fn report_at(&self, first_dispatch: bool, end: Instant, lines: &AtomicU32) -> Option<Report> {
        let elapsed = end.saturating_duration_since(self.started);
        claim_line(lines, first_dispatch, elapsed).then(|| Report {
            context_to_dispatch_us: first_dispatch
                .then(|| micros(self.started.saturating_duration_since(self.created))),
            total_us: micros(elapsed),
            phases: std::array::from_fn(|i| micros(self.phases[i].get())),
        })
    }
}

#[inline]
pub(super) fn mark(timing: Option<&Timing>) -> Option<Instant> {
    timing.map(|_| Instant::now())
}

#[inline]
pub(super) fn finish(timing: Option<&Timing>, phase: Phase, began: Option<Instant>) {
    if let (Some(timing), Some(began)) = (timing, began) {
        timing.add(phase, began, Instant::now());
    }
}

#[inline]
pub(super) fn measure<T>(timing: Option<&Timing>, phase: Phase, f: impl FnOnce() -> T) -> T {
    let began = mark(timing);
    let result = f();
    finish(timing, phase, began);
    result
}

pub(super) fn destruction_started(created: Option<Instant>) -> Option<Instant> {
    created
        .filter(|_| LINES.load(Relaxed) < LINE_LIMIT)
        .map(|_| Instant::now())
}

pub(super) fn slow_destruction(began: Option<Instant>) -> Option<u64> {
    let elapsed = began?.elapsed();
    claim_line(&LINES, false, elapsed).then(|| micros(elapsed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_and_slow_events_share_one_bounded_budget() {
        let lines = AtomicU32::new(0);
        let start = Instant::now();
        let timing = Timing::at(start, start + Duration::from_millis(7));
        assert!(
            timing
                .report_at(false, start + Duration::from_millis(8), &lines)
                .is_none()
        );
        let first = timing
            .report_at(true, start + Duration::from_millis(8), &lines)
            .unwrap();
        assert_eq!(first.context_to_dispatch_us, Some(7_000));
        assert_eq!(first.total_us, 1_000);
        for _ in 1..LINE_LIMIT {
            let slow = timing
                .report_at(false, start + Duration::from_millis(27), &lines)
                .unwrap();
            assert_eq!(slow.context_to_dispatch_us, None);
            assert_eq!(slow.total_us, 20_000);
        }
        assert!(
            timing
                .report_at(true, start + Duration::from_secs(1), &lines)
                .is_none()
        );
        assert_eq!(lines.load(Relaxed), LINE_LIMIT);
    }

    #[test]
    fn phase_durations_add_without_clock_regression_or_overflow() {
        let lines = AtomicU32::new(0);
        let start = Instant::now();
        let timing = Timing::at(start + Duration::from_micros(4), start);
        timing.add(Phase::NgxLock, start, start + Duration::from_micros(3));
        timing.add(Phase::NgxLock, start, start + Duration::from_micros(5));
        timing.add(Phase::NgxLock, start + Duration::from_micros(9), start);
        timing.phases[Phase::Evaluate as usize].set(Duration::MAX);
        timing.add(Phase::Evaluate, start, start + Duration::from_micros(1));
        let report = timing.report_at(true, start, &lines).unwrap();
        assert_eq!(report.context_to_dispatch_us, Some(0));
        assert_eq!(report.us(Phase::NgxLock), 8);
        assert_eq!(report.us(Phase::Create), 0);
        assert_eq!(report.us(Phase::Evaluate), u64::MAX);
    }

    #[test]
    fn concurrent_dispatches_cannot_overrun_the_shared_budget() {
        let lines = AtomicU32::new(0);
        let runs = AtomicU32::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..LINE_LIMIT {
                        if claim_line(&lines, true, Duration::ZERO) {
                            runs.fetch_add(1, Relaxed);
                        }
                    }
                });
            }
        });
        assert_eq!(lines.load(Relaxed), LINE_LIMIT);
        assert_eq!(runs.load(Relaxed), LINE_LIMIT);
    }

    #[test]
    fn disabled_measurement_runs_its_body_once() {
        let calls = Cell::new(0);
        let result = measure(None, Phase::Guides, || {
            calls.set(calls.get() + 1);
            7
        });
        assert_eq!(calls.get(), 1);
        assert_eq!(result, 7);
        assert!(Timing::start(None).is_none());
        assert!(destruction_started(None).is_none());
        assert!(slow_destruction(None).is_none());
    }
}
