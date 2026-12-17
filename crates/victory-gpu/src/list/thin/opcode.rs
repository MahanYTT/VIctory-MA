//! Optional per-opcode attribution of the last deferred recording in a slow batch.
//! Set VICTORY_THIN_TRACE_OPS=1 together with a positive VICTORY_THIN_TRACE_MS.
//! Durations are wall time inside the opcode, not a CPU-work measurement.

use smallvec::SmallVec;
use std::fmt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

const TOP: usize = 4;
const SLOW: Duration = Duration::from_millis(2);
const MAX_REPORTS: usize = 96;
static REPORTS: AtomicUsize = AtomicUsize::new(0);

/// Called only after the caller has enabled the existing chunk trace.
pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("VICTORY_THIN_TRACE_OPS").as_deref() == Ok("1"))
        && REPORTS.load(Relaxed) < MAX_REPORTS
}

#[derive(Clone, Copy)]
struct Span {
    name: &'static str,
    ordinal: u64,
    at: Instant,
    elapsed: Duration,
    tid: u32,
    worker: bool,
}

#[derive(Clone, Default)]
pub(super) struct Samples {
    slow: SmallVec<[Span; TOP]>,
    close: Option<Span>,
    #[cfg(test)]
    include_fast: bool,
}

impl Samples {
    pub(super) fn start(&mut self, name: &'static str, ordinal: u64, close: bool) -> OpGuard<'_> {
        OpGuard {
            samples: self,
            name,
            ordinal,
            close,
            at: Instant::now(),
        }
    }

    fn keep(&mut self, span: Span, close: bool) {
        if close {
            self.close = Some(span);
            return;
        }
        #[cfg(test)]
        let min = if self.include_fast {
            Duration::ZERO
        } else {
            SLOW
        };
        #[cfg(not(test))]
        let min = SLOW;
        if span.elapsed < min {
            return;
        }
        let rank = self.slow.partition_point(|s| s.elapsed >= span.elapsed);
        if rank < TOP {
            if self.slow.len() == TOP {
                self.slow.pop();
            }
            self.slow.insert(rank, span);
        }
    }

    pub(super) fn extend(&mut self, from: Self, tid: u32, worker: bool) {
        // Keep order within ties across chunks as well as within a chunk.
        for mut span in from.slow {
            span.tid = tid;
            span.worker = worker;
            self.keep(span, false);
        }
        if let Some(mut span) = from.close {
            span.tid = tid;
            span.worker = worker;
            self.keep(span, true);
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.slow.is_empty() && self.close.is_none()
    }

    pub(super) fn report(&self, submit: Instant, finished: Instant) {
        if self.is_empty() || !claim_report(&REPORTS) {
            return;
        }
        tracing::info!(
            min_ms = SLOW.as_millis() as u64,
            slow = %Rows { spans: &self.slow, submit, finished },
            close = %Rows { spans: self.close.as_slice(), submit, finished },
            "deferred lists: opcode timings (name,chunk_call,start_ns,duration_ns,overlap_ns,tid,worker)"
        );
    }

    #[cfg(test)]
    pub(super) fn measuring_everything() -> Self {
        Self {
            include_fast: true,
            ..Default::default()
        }
    }

    #[cfg(test)]
    pub(super) fn names_in_execution_order(&self) -> Vec<&'static str> {
        let mut spans: Vec<_> = self.slow.iter().chain(&self.close).collect();
        spans.sort_by_key(|s| s.ordinal);
        spans.into_iter().map(|s| s.name).collect()
    }
}

fn claim_report(reports: &AtomicUsize) -> bool {
    reports
        .fetch_update(Relaxed, Relaxed, |n| (n < MAX_REPORTS).then_some(n + 1))
        .is_ok()
}

/// Drop also covers opcodes whose original dispatch ends with `continue`.
pub(super) struct OpGuard<'a> {
    samples: &'a mut Samples,
    name: &'static str,
    ordinal: u64,
    close: bool,
    at: Instant,
}

impl Drop for OpGuard<'_> {
    fn drop(&mut self) {
        let span = Span {
            name: self.name,
            ordinal: self.ordinal,
            at: self.at,
            elapsed: self.at.elapsed(),
            tid: 0,
            worker: false,
        };
        self.samples.keep(span, self.close);
    }
}

struct Rows<'a> {
    spans: &'a [Span],
    submit: Instant,
    finished: Instant,
}

impl fmt::Display for Rows<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, s) in self.spans.iter().enumerate() {
            if i != 0 {
                f.write_str(";")?;
            }
            let start_ns = s.at.saturating_duration_since(self.submit).as_nanos() as i128
                - self.submit.saturating_duration_since(s.at).as_nanos() as i128;
            let overlap = (s.at + s.elapsed)
                .min(self.finished)
                .saturating_duration_since(s.at.max(self.submit));
            write!(
                f,
                "{},{},{start_ns},{},{},{},{}",
                s.name,
                s.ordinal,
                s.elapsed.as_nanos(),
                overlap.as_nanos(),
                s.tid,
                u8::from(s.worker)
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(name: &'static str, at: Instant, elapsed: Duration) -> Span {
        Span {
            name,
            ordinal: 1,
            at,
            elapsed,
            tid: 0,
            worker: false,
        }
    }

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn keeps_bounded_top_slow_operations_ties_and_exact_close_across_chunks() {
        let base = Instant::now();
        let mut first = Samples::default();
        for (name, elapsed) in [
            ("under", ms(1)),
            ("tie-a", SLOW),
            ("four", ms(4)),
            ("tie-b", SLOW),
        ] {
            first.keep(span(name, base, elapsed), false);
        }
        assert_eq!(
            first.slow.iter().map(|s| s.name).collect::<Vec<_>>(),
            ["four", "tie-a", "tie-b"]
        );
        let mut second = Samples::default();
        for (name, elapsed) in [
            ("tie-c", SLOW),
            ("one", ms(1)),
            ("six", ms(6)),
            ("eight", ms(8)),
            ("tie-d", SLOW),
        ] {
            second.keep(span(name, base, elapsed), false);
        }
        second.keep(span("CLOSE", base + ms(9), Duration::from_micros(20)), true);

        let mut both = Samples::default();
        both.extend(first, 9, true);
        both.extend(second, 11, false);
        let got: Vec<_> = both
            .slow
            .iter()
            .map(|s| (s.name, s.tid, s.worker))
            .collect();
        assert_eq!(
            got,
            [
                ("eight", 11, false),
                ("six", 11, false),
                ("four", 9, true),
                ("tie-a", 9, true)
            ]
        );
        assert!(!both.slow.spilled());
        let close = both.close.unwrap();
        assert_eq!(
            (close.name, close.elapsed, close.tid, close.worker),
            ("CLOSE", Duration::from_micros(20), 11, false)
        );
    }

    #[test]
    fn uses_exact_whole_times_and_clips_only_the_submit_overlap() {
        let base = Instant::now();
        let mut samples = Samples::default();
        samples.keep(span("RESET", base, ms(5)), false);
        samples.keep(span("CLOSE", base + ms(6), ms(3)), true);
        let submit = base + ms(2);
        let finished = base + ms(7);
        assert_eq!(
            (Rows {
                spans: &samples.slow,
                submit,
                finished
            })
            .to_string(),
            "RESET,1,-2000000,5000000,3000000,0,0",
        );
        assert_eq!(
            (Rows {
                spans: samples.close.as_slice(),
                submit,
                finished
            })
            .to_string(),
            "CLOSE,1,4000000,3000000,1000000,0,0",
        );
    }

    #[test]
    fn caps_reporting_at_exact_process_budget() {
        let isolated = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let jobs: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| (0..64).filter(|_| claim_report(&isolated)).count()))
                .collect();
            let claimed = jobs
                .into_iter()
                .map(|job| job.join().unwrap())
                .sum::<usize>();
            assert_eq!(claimed, MAX_REPORTS);
        });
        assert!(!claim_report(&isolated));
        assert_eq!(isolated.load(Relaxed), MAX_REPORTS);
    }
}
