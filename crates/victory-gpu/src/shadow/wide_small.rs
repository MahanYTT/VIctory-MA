//! `VICTORY_WIDE_SMALL` (on by default, `0` turns it off): a call of
//! [`super::wide_for_each_priced`] priced by its work.
//!
//! Each caller gives an estimate of its work ([`Work`]: its items and its
//! bytes, each kind with its weight), and:
//! - under the fan-out's price ([`THRESHOLD_NS`]) the call runs inline on the
//!   calling thread, avoiding worker wakeups and condvar joins for small
//!   batches;
//! - above it, one helper is woken for each [`SHARE_NS`] of work, one at
//!   least, at most the threads kept and one fewer than the jobs.
//!
//! Off (`VICTORY_WIDE_SMALL=0`), every multi-item call wakes helpers as before.

/// The fan-out's price: under this much estimated work (nanoseconds, sum
/// across items), the batch runs inline on the calling thread.
pub(crate) const THRESHOLD_NS: u64 = 60_000;

/// Above [`THRESHOLD_NS`], wake one helper per this much work.
pub(crate) const SHARE_NS: u64 = 60_000;

/// A copy's refresh (write-watch query, guard check, and dirty page scan).
const SPAN_NS: u64 = 10_000;
/// A byte of a copy's refreshed range (10 GB/s).
const SPAN_PS: u64 = 100;
/// A piece of memory copied or compared, beyond its bytes.
const PIECE_NS: u64 = SPAN_NS;
/// A byte copied or compared in memory (10 GB/s).
const COPY_PS: u64 = 100;

/// Estimated total work for a parallel batch, in nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Work(pub(crate) u64);

fn weigh(count: usize, ns: u64, bytes: usize, ps: u64) -> u64 {
    (count as u64)
        .saturating_mul(ns)
        .saturating_add((bytes as u64).saturating_mul(ps) / 1000)
}

impl Work {
    /// `count` copies' refreshes totalling `bytes` bytes.
    pub(crate) fn refreshes(count: usize, bytes: usize) -> Work {
        Work(weigh(count, SPAN_NS, bytes, SPAN_PS))
    }

    /// `count` memory pieces copied or compared totalling `bytes` bytes.
    pub(crate) fn bytes(count: usize, bytes: usize) -> Work {
        Work(weigh(count, PIECE_NS, bytes, COPY_PS))
    }
}

/// Where a batch's jobs run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    /// Run all jobs inline on the calling thread.
    Here,
    /// Wake this many helper threads; the calling thread helps drain the rest.
    Wake(usize),
}

/// Decides how many helpers to wake for `jobs` jobs of `work` total cost with
/// `threads` helpers available.
pub(crate) fn plan(small: bool, work: Work, jobs: usize, threads: usize) -> Plan {
    if jobs < 2 || threads == 0 {
        return Plan::Here;
    }
    let most = (jobs - 1).min(threads);
    if !small {
        return Plan::Wake(most);
    }
    if work.0 < THRESHOLD_NS {
        Plan::Here
    } else {
        Plan::Wake(((work.0 / SHARE_NS) as usize).clamp(1, most.max(1)))
    }
}

/// Whether work-priced fan-out is enabled (`VICTORY_WIDE_SMALL`, default ON).
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = !std::env::var("VICTORY_WIDE_SMALL")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"));
        tracing::info!(
            on,
            threshold_us = THRESHOLD_NS / 1000,
            share_us = SHARE_NS / 1000,
            "work spread over threads priced by its estimate (VICTORY_WIDE_SMALL=0 wakes helpers for every batch)"
        );
        on
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn priced(n: u64) -> Work {
        Work(n * THRESHOLD_NS)
    }

    fn small() -> Work {
        Work(THRESHOLD_NS / 4)
    }

    #[test]
    fn estimate_counts_items_and_bytes() {
        let threads = 3;
        let p = |work: Work, jobs: usize| plan(true, work, jobs, threads);
        assert_eq!(p(Work::refreshes(4, 4 * 4096), 4), Plan::Here);
        assert_eq!(p(Work::refreshes(5, 5 * 256), 5), Plan::Here);
        assert_eq!(p(Work::refreshes(60, 60 << 12), 60), Plan::Wake(threads));
        assert_ne!(p(Work::refreshes(4, 8 << 20), 4), Plan::Here);
        assert_ne!(p(Work::bytes(2, 1 << 20), 2), Plan::Here);
        assert_eq!(p(Work::bytes(2, 256 << 10), 2), Plan::Here);
        assert_eq!(p(priced(1), 100), Plan::Wake(1));
        assert_eq!(p(priced(2), 100), Plan::Wake(2));
        assert_eq!(p(priced(1000), 100), Plan::Wake(threads));
        assert_eq!(p(priced(1000), 2), Plan::Wake(1));
        assert_eq!(p(priced(1000), 1), Plan::Here);
        assert_eq!(p(priced(1000), 0), Plan::Here);
        assert_eq!(plan(false, small(), 9, threads), Plan::Wake(threads));
        assert_eq!(plan(false, small(), 2, threads), Plan::Wake(1));
        assert_eq!(plan(false, priced(1000), 1, threads), Plan::Here);
        assert_eq!(p(Work::bytes(usize::MAX, usize::MAX), 100), Plan::Wake(threads));
    }
}
