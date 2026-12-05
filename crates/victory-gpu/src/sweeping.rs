//! The once-a-second sweep (`crate::host`'s `sweep`) in bounded steps.
//!
//! A full log of a scripted walk (RX 7900 XTX, Series X profile, 1440p,
//! 2026-11-30) put the worst frames on the sweep, which runs on the
//! submitting thread: every frame over 200 ms in the first 75 s (22 of 22)
//! and 18 of 22 over 100 ms once settled fell in or right after one. While
//! the card was at its room line `crate::resource::let_go_idle` walked all
//! 46,000-77,000 textures under the table's lock, sorted those idle 5 s and
//! locked each, letting little go (70,000 looked at, about 76 MB a sweep):
//! 55-81 ms a sweep, 7-10 ms settled; the slot eviction walked them all again
//! and let nothing go in the whole run. The title's own texture creation
//! waits on that lock meanwhile.
//!
//! What is here is the part that needs no device: a walk over part of a
//! table from where the last one stopped, under a count and a clock
//! ([`walk`]); the extra parts of a sweep run in turn ([`in_turn`]); the slot
//! eviction's rest after a pass that let nothing go ([`BackOff`]); and the
//! time each part took, for the frame-rate report ([`line`]).
//!
//! Switches (on unless `=0`; `=0` is the code path as before):
//! `VICTORY_SWEEP_BOUNDED` (the resource sweep's walks under the count and
//! the clock), `VICTORY_SLOT_EVICT_BOUNDED` (the slot eviction's, with its
//! rest), `VICTORY_SWEEP_SPREAD` (the extra parts in turn). Numbers:
//! `VICTORY_SWEEP_BUDGET_MS` (3), `VICTORY_SLOT_EVICT_BACKOFF_MS` (30,000; 0:
//! no rest).
#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// Entries a bounded walk looks at, at most, in one sweep: as the part of
/// the table the sweep looks at while textures are kept for minutes.
pub(crate) const PART: usize = 8192;

/// A walk reads the clock every this many entries: a look at an entry is
/// tens of nanoseconds, the clock 25. Checking every 32 entries halves
/// time-budget overshoot when a visit locks per-texture state.
pub(crate) const CLOCK_EVERY: usize = 32;

/// How long a copy found still held (by a slot, a list) is passed over by
/// the bounded sweep before it is looked at again. Matches the default
/// slot-eviction backoff so bindless-pinned textures are not re-sorted and
/// re-locked every 5 seconds.
pub(crate) const HELD_MS: u64 = 30_000;

/// What the slot eviction's use of the card must have risen by (percent of
/// the budget) to end its rest early.
pub(crate) const RISE_PERCENT: u64 = 5;

/// Shared wall-clock deadline threaded across all sub-steps of a bounded sweep
/// (`None` when unbounded, such as an explicit flush or `VICTORY_SWEEP_BOUNDED=0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Deadline {
    until: Option<std::time::Instant>,
}

impl Deadline {
    pub(crate) fn bounded(from: std::time::Instant) -> Self {
        Self { until: Some(from + budget()) }
    }

    pub(crate) const fn unbounded() -> Self {
        Self { until: None }
    }

    #[cfg(test)]
    pub(crate) const fn at(until: std::time::Instant) -> Self {
        Self { until: Some(until) }
    }

    /// Returns a sub-deadline `from + total * num / den`, clamped to `self` so
    /// an earlier sub-step can never push later sub-steps past the sweep deadline.
    pub(crate) fn sub_budget(
        self,
        from: std::time::Instant,
        total: std::time::Duration,
        num: u32,
        den: u32,
    ) -> Self {
        let Some(outer) = self.until else {
            return Self::unbounded();
        };
        let slice = (total / den.max(1)).saturating_mul(num);
        Self { until: Some((from + slice).min(outer)) }
    }

    /// Extends a bounded deadline to at least `from + floor` so an earlier
    /// sub-step overshoot or lock wait cannot starve a later walk to 0 ms.
    /// Unbounded deadlines remain unbounded.
    pub(crate) fn at_least(self, from: std::time::Instant, floor: std::time::Duration) -> Self {
        let Some(outer) = self.until else {
            return Self::unbounded();
        };
        Self { until: Some(outer.max(from + floor)) }
    }

    pub(crate) fn expired(self) -> bool {
        self.until.is_some_and(|u| std::time::Instant::now() >= u)
    }
}

/// Where a [`walk`] stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Walked {
    /// Entries looked at.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) looked: usize,
    /// The key to go on from at the next walk (0 once the end was reached).
    pub(crate) resume: usize,
    /// The walk reached the table's end: the next starts at its beginning.
    pub(crate) wrapped: bool,
    /// The walk stopped as its time was up.
    pub(crate) timed_out: bool,
}

/// Walks `keys` (a table's keys in order, from where the last walk stopped)
/// and gives each to `visit`, at most `most` of them, until `out_of_time`
/// says so (asked every [`CLOCK_EVERY`] entries, never before the first) or
/// `visit` returns `true` (done: the walk goes on after that key next time).
pub(crate) fn walk(
    keys: impl IntoIterator<Item = usize>,
    most: usize,
    out_of_time: impl FnMut() -> bool,
    visit: impl FnMut(usize) -> bool,
) -> Walked {
    walk_every(keys, most, CLOCK_EVERY, out_of_time, visit)
}

/// As [`walk`], checking `out_of_time` every `clock_every` entries (for walks
/// whose per-entry check touches OS page mappings or mutexes).
pub(crate) fn walk_every(
    keys: impl IntoIterator<Item = usize>,
    most: usize,
    clock_every: usize,
    mut out_of_time: impl FnMut() -> bool,
    mut visit: impl FnMut(usize) -> bool,
) -> Walked {
    let step = clock_every.max(1);
    let mut w = Walked { looked: 0, resume: 0, wrapped: false, timed_out: false };
    for key in keys {
        if w.looked >= most {
            w.resume = key;
            return w;
        }
        if w.looked > 0 && w.looked.is_multiple_of(step) && out_of_time() {
            w.resume = key;
            w.timed_out = true;
            return w;
        }
        w.looked += 1;
        if visit(key) {
            w.resume = key.saturating_add(1);
            return w;
        }
    }
    w.wrapped = true;
    w
}

/// Drains up to `most` items from the front of `queue`, checking `out_of_time`
/// every `check_every` items (never before the first) so any unprocessed tail
/// stays queued in order for the next sweep. Returns `(processed, timed_out)`.
pub(crate) fn drain_bounded<T>(
    queue: &mut std::collections::VecDeque<T>,
    most: usize,
    check_every: usize,
    mut out_of_time: impl FnMut() -> bool,
    mut visit: impl FnMut(T),
) -> (usize, bool) {
    let step = check_every.max(1);
    let mut processed = 0usize;
    while processed < most {
        if queue.is_empty() {
            return (processed, false);
        }
        if processed > 0 && processed.is_multiple_of(step) && out_of_time() {
            return (processed, true);
        }
        let Some(item) = queue.pop_front() else {
            return (processed, false);
        };
        processed += 1;
        visit(item);
    }
    (processed, false)
}

/// Runs the `parts` extra parts of a sweep in turn, from `start`: `run(part)`
/// says whether that part did work; once one has, the next runs only while
/// `more()` (time left). Returns the part the next sweep starts from: the
/// first not run, or with all run the one after `start`. So with each part
/// costly, one a sweep and each at least every `parts` sweeps; with each
/// cheap, all at every sweep, as before.
pub(crate) fn in_turn(start: usize, parts: usize, mut more: impl FnMut() -> bool, mut run: impl FnMut(usize) -> bool) -> usize {
    if parts == 0 {
        return 0;
    }
    let mut worked = false;
    for i in 0..parts {
        let part = (start + i) % parts;
        if worked && !more() {
            return part;
        }
        worked |= run(part);
    }
    (start + 1) % parts
}

/// A window of candidate copies: how many went, their bytes, and whether
/// the clock stopped the loop before it reached another candidate.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Evicted {
    pub(crate) copies: u64,
    pub(crate) bytes: u64,
    pub(crate) timed_out: bool,
}

/// Tries the candidates in order until the bytes actually released meet
/// `need`, or the clock runs out. Give at least one a try. Failed attempts
/// do not use up the byte allowance.
#[cfg(test)]
pub(crate) fn evict_window<T>(
    candidates: impl IntoIterator<Item = T>,
    need: u64,
    mut out_of_time: impl FnMut() -> bool,
    mut evict: impl FnMut(T) -> Option<u64>,
) -> Evicted {
    let mut result = Evicted::default();
    for (i, at) in candidates.into_iter().enumerate() {
        if result.bytes >= need {
            break;
        }
        if i > 0 && out_of_time() {
            result.timed_out = true;
            break;
        }
        if let Some(bytes) = evict(at) {
            result.copies += 1;
            result.bytes += bytes;
        }
    }
    result
}

/// As [`evict_window`], draining from the front of `candidates` so any
/// unprocessed tail remains queued for the next pass when `out_of_time` hits.
pub(crate) fn evict_window_drain<T>(
    candidates: &mut std::collections::VecDeque<T>,
    need: u64,
    mut out_of_time: impl FnMut() -> bool,
    mut evict: impl FnMut(T) -> Option<u64>,
) -> Evicted {
    let mut result = Evicted::default();
    let mut tried = 0usize;
    while result.bytes < need {
        if candidates.is_empty() {
            break;
        }
        if tried > 0 && out_of_time() {
            result.timed_out = true;
            break;
        }
        let Some(at) = candidates.pop_front() else {
            break;
        };
        tried += 1;
        if let Some(bytes) = evict(at) {
            result.copies += 1;
            result.bytes += bytes;
        }
    }
    result
}

/// Whether the current pass released a copy or left candidates untried.
pub(crate) struct EvictionPass {
    released: bool,
    cut_short: bool,
}

impl EvictionPass {
    pub(crate) const fn new() -> Self {
        Self { released: false, cut_short: false }
    }

    pub(crate) fn rest_after(&mut self, wrapped: bool, released: u64, cut_short: bool) -> bool {
        self.released |= released > 0;
        self.cut_short |= cut_short;
        wrapped && !self.released && !self.cut_short
    }
}

/// The slot eviction's rest after a whole pass that let nothing go: until
/// when, and the card's use and whether there was room for textures then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BackOff {
    until_ms: u64,
    used: u64,
    room: bool,
}

impl BackOff {
    /// A rest of `ms` from `now_ms`, with the card's `used` bytes and
    /// whether textures had room (`crate::resource::room`) then.
    pub(crate) fn new(now_ms: u64, ms: u64, used: u64, room: bool) -> Self {
        Self { until_ms: now_ms.saturating_add(ms), used, room }
    }

    /// Whether the rest is over at `now_ms` with the card's `used` bytes of
    /// `budget` and `room` as now: its time is up, the use rose by
    /// [`RISE_PERCENT`] of the budget since it began, or textures had room
    /// then and are refused it now. (Refused all along, it waits its time:
    /// at 93 % of the budget that was every sweep, and every pass let
    /// nothing go.)
    pub(crate) fn over(&self, now_ms: u64, used: u64, budget: u64, room: bool) -> bool {
        let rise = (budget / 100).saturating_mul(RISE_PERCENT);
        let rose = rise > 0 && used >= self.used.saturating_add(rise);
        now_ms >= self.until_ms || rose || (self.room && !room)
    }
}

/// The parts of a sweep, timed apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Part {
    /// The settle a submission makes for a sweep behind flights.
    Drain,
    /// What comes first: residency, spare trims, the memory line.
    Light,
    /// The pipeline library's trim.
    Pipeline,
    /// Copies of windows of title memory (`crate::shadow::let_go_idle`).
    Shadow,
    /// Staging buffers of textures (`crate::texture::let_go_idle`).
    Staging,
    /// Host copies of textures the title fills (`crate::resource::let_go_idle`).
    Resource,
    /// Placed render targets whose memory went (`crate::resource`).
    DeadTargets,
    /// The slot eviction (`VICTORY_SLOT_EVICT=1`).
    SlotEvict,
    /// The sweep as a whole (without the drain).
    Whole,
}

const PARTS: usize = 9;
const NAMES: [&str; PARTS] =
    ["drain for it", "first", "pipelines", "windows", "staging", "textures", "dead targets", "slot eviction", "whole"];

/// Per part since the last line: calls, microseconds in all, the longest,
/// walks stopped at the time budget.
static TOOK: [[AtomicU64; 4]; PARTS] = [const { [const { AtomicU64::new(0) }; 4] }; PARTS];

/// A walk of the sweep running now stopped at its budget.
static HIT: AtomicBool = AtomicBool::new(false);

/// `part` ran from `since` to now.
pub(crate) fn took(part: Part, since: std::time::Instant) {
    let us = since.elapsed().as_micros() as u64;
    let row = &TOOK[part as usize];
    row[0].fetch_add(1, Relaxed);
    row[1].fetch_add(us, Relaxed);
    row[2].fetch_max(us, Relaxed);
}

/// A walk of `part` stopped as its time was up.
pub(crate) fn hit_budget(part: Part) {
    TOOK[part as usize][3].fetch_add(1, Relaxed);
    HIT.store(true, Relaxed);
}

/// The sweep that began at `since` ends: timed as a whole, and counted as
/// one that hit its budget if a walk of it did.
pub(crate) fn swept(since: std::time::Instant) {
    took(Part::Whole, since);
    if HIT.swap(false, Relaxed) {
        TOOK[Part::Whole as usize][3].fetch_add(1, Relaxed);
    }
}

/// The line's text from the counts since the last (`[calls, us, longest us,
/// stopped]` per [`Part`]); `None` when no sweep ran nor drained.
fn text(took: [[u64; 4]; PARTS], budget_ms: u64) -> Option<String> {
    let whole = took[Part::Whole as usize];
    if whole[0] == 0 && took[Part::Drain as usize][0] == 0 {
        return None;
    }
    let ms = |us: u64| us as f64 / 1e3;
    let parts: Vec<String> = (0..PARTS - 1)
        .filter(|&i| took[i][0] > 0)
        .map(|i| {
            let [calls, us, longest, stopped] = took[i];
            let stopped = if stopped > 0 { format!(", {stopped} stopped at the budget") } else { String::new() };
            format!("{} {calls}x longest {:.1} all {:.1}{stopped}", NAMES[i], ms(longest), ms(us))
        })
        .collect();
    Some(format!(
        "the sweep since the last line: {} sweeps, the longest {:.1} ms, {:.1} ms in all, {} with a walk stopped at the time \
         budget ({budget_ms} ms, VICTORY_SWEEP_BUDGET_MS); by part (ms): {}",
        whole[0],
        ms(whole[2]),
        ms(whole[1]),
        whole[3],
        parts.join("; ")
    ))
}

/// For the frame-rate report: the time of each part of the sweep since the
/// last line (the existing lines timed `crate::resource::let_go_idle` alone).
pub(crate) fn line() {
    let took = TOOK.each_ref().map(|row| row.each_ref().map(|n| n.swap(0, Relaxed)));
    if let Some(text) = text(took, budget_ms()) {
        tracing::info!("{text}");
    }
}

/// A number from the environment, read once by its caller.
fn number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse().ok()
}

/// `VICTORY_SWEEP_BUDGET_MS` (3; 1 to 1,000): the time a bounded walk of
/// the sweep may take.
pub(crate) fn budget_ms() -> u64 {
    static MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MS.get_or_init(|| number("VICTORY_SWEEP_BUDGET_MS").unwrap_or(3).clamp(1, 1000))
}

/// [`budget_ms`] as a duration.
pub(crate) fn budget() -> std::time::Duration {
    std::time::Duration::from_millis(budget_ms())
}

/// `VICTORY_SLOT_EVICT_BACKOFF_MS` (30,000; 0: none): the slot eviction's
/// rest after a whole pass that let nothing go.
pub(crate) fn backoff_ms() -> u64 {
    static MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MS.get_or_init(|| number("VICTORY_SLOT_EVICT_BACKOFF_MS").unwrap_or(30_000))
}

/// The resource sweep's walks under [`PART`] and [`budget`], with held
/// copies passed over for [`HELD_MS`] (`VICTORY_SWEEP_BOUNDED=0`: all of
/// the table at once, as before).
#[cfg(windows)]
pub(crate) fn bounded() -> bool {
    crate::toggled!("VICTORY_SWEEP_BOUNDED")
}

/// The slot eviction's walk under [`PART`] and [`budget`], with its rest
/// ([`BackOff`]; `VICTORY_SLOT_EVICT_BOUNDED=0`: all at once, every sweep).
#[cfg(windows)]
pub(crate) fn slot_bounded() -> bool {
    crate::toggled!("VICTORY_SLOT_EVICT_BOUNDED")
}

/// The sweep's extra parts in turn ([`in_turn`]; `VICTORY_SWEEP_SPREAD=0`:
/// all at every sweep, as before).
#[cfg(windows)]
pub(crate) fn spread() -> bool {
    crate::toggled!("VICTORY_SWEEP_SPREAD")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_walk_stops_at_its_count_and_goes_on_from_there() {
        let keys: Vec<usize> = (10..30).collect();
        let mut seen = Vec::new();
        let w = walk(keys.iter().copied(), 5, || false, |k| {
            seen.push(k);
            false
        });
        assert_eq!(seen, [10, 11, 12, 13, 14]);
        assert_eq!(w, Walked { looked: 5, resume: 15, wrapped: false, timed_out: false });
        // The next from there, to the end.
        let w = walk(keys.iter().copied().filter(|&k| k >= w.resume), 100, || false, |_| false);
        assert_eq!(w, Walked { looked: 15, resume: 0, wrapped: true, timed_out: false });
    }

    #[test]
    fn a_walk_asks_the_clock_every_so_often_and_stops_when_time_is_up() {
        // A clock that says "up" at its third reading.
        let mut readings = 0;
        let w = walk(0..10_000usize, usize::MAX, || {
            readings += 1;
            readings >= 3
        }, |_| false);
        assert_eq!(readings, 3);
        assert_eq!(w.looked, 3 * CLOCK_EVERY);
        assert_eq!(w.resume, 3 * CLOCK_EVERY);
        assert!(w.timed_out && !w.wrapped);
    }

    #[test]
    fn a_walk_never_stops_for_time_before_its_first_entry() {
        let w = walk([7usize, 8], usize::MAX, || true, |_| false);
        // Two entries: the clock is first asked at CLOCK_EVERY.
        assert_eq!(w, Walked { looked: 2, resume: 0, wrapped: true, timed_out: false });
    }

    #[test]
    fn a_walk_that_is_done_goes_on_after_the_last_key() {
        let w = walk([3usize, 9, 20], usize::MAX, || false, |k| k == 9);
        assert_eq!(w, Walked { looked: 2, resume: 10, wrapped: false, timed_out: false });
    }

    #[test]
    fn deadline_at_least_grants_floor_when_outer_is_expired() {
        let now = std::time::Instant::now();
        let floor = std::time::Duration::from_millis(3);
        let past = Deadline::at(now - std::time::Duration::from_millis(2));
        let extended = past.at_least(now, floor);
        assert_eq!(extended.until, Some(now + floor));

        let generous = Deadline::at(now + std::time::Duration::from_millis(10));
        assert_eq!(generous.at_least(now, floor).until, Some(now + std::time::Duration::from_millis(10)));

        assert_eq!(Deadline::unbounded().at_least(now, floor).until, None);
    }

    #[test]
    fn a_walk_over_nothing_wraps() {
        let w = walk(std::iter::empty(), PART, || true, |_| true);
        assert_eq!(w, Walked { looked: 0, resume: 0, wrapped: true, timed_out: false });
    }

    #[test]
    fn costly_parts_take_turns_one_a_sweep() {
        let mut start = 0;
        let mut ran = Vec::new();
        for _ in 0..6 {
            start = in_turn(start, 3, || false, |p| {
                ran.push(p);
                true
            });
        }
        assert_eq!(ran, [0, 1, 2, 0, 1, 2]);
    }

    #[test]
    fn cheap_parts_all_run_at_every_sweep() {
        let mut ran = Vec::new();
        let next = in_turn(1, 3, || true, |p| {
            ran.push(p);
            true
        });
        assert_eq!(ran, [1, 2, 0]);
        assert_eq!(next, 2);
    }

    #[test]
    fn a_part_with_nothing_to_do_gives_its_turn_to_the_next() {
        let mut ran = Vec::new();
        // Part 1 has nothing to do; time is always up.
        let next = in_turn(1, 3, || false, |p| {
            ran.push(p);
            p != 1
        });
        assert_eq!(ran, [1, 2]);
        assert_eq!(next, 0);
    }

    #[test]
    fn a_pass_with_untried_eviction_candidates_does_not_rest() {
        let mut pass = EvictionPass::new();
        assert!(!pass.rest_after(false, 0, true), "first window left candidates behind");
        assert!(!pass.rest_after(true, 0, false), "wrapping the table does not finish those attempts");

        let mut pass = EvictionPass::new();
        assert!(!pass.rest_after(true, 0, true), "the final window can also leave work behind");

        let mut pass = EvictionPass::new();
        assert!(!pass.rest_after(false, 0, false));
        assert!(pass.rest_after(true, 0, false), "a complete pass that took nothing can rest");

        let mut pass = EvictionPass::new();
        assert!(!pass.rest_after(false, 1, false));
        assert!(!pass.rest_after(true, 0, false), "a pass which freed a copy stays active");
    }

    #[test]
    fn renewed_eviction_candidates_leave_time_and_bytes_for_the_next() {
        let mut attempts = Vec::new();
        let cut = evict_window([10, 20, 30], 64, || true, |at| {
            attempts.push(at);
            None
        });
        assert_eq!(attempts, [10]);
        assert_eq!(cut, Evicted { copies: 0, bytes: 0, timed_out: true });
        assert!(!EvictionPass::new().rest_after(true, cut.copies, cut.timed_out));

        attempts.clear();
        let freed = evict_window([10, 20, 30], 64, || false, |at| {
            attempts.push(at);
            (at == 20).then_some(64)
        });
        assert_eq!(attempts, [10, 20]);
        assert_eq!(freed, Evicted { copies: 1, bytes: 64, timed_out: false });
    }

    #[test]
    fn evict_window_drain_keeps_unprocessed_tail_on_timeout_and_stops_at_need() {
        let mut queue = std::collections::VecDeque::from([10, 20, 30, 40]);
        let mut attempts = Vec::new();
        let cut = evict_window_drain(&mut queue, 64, || true, |at| {
            attempts.push(at);
            None
        });
        assert_eq!(attempts, [10]);
        assert_eq!(cut, Evicted { copies: 0, bytes: 0, timed_out: true });
        assert_eq!(queue.into_iter().collect::<Vec<_>>(), [20, 30, 40]);

        let mut queue = std::collections::VecDeque::from([10, 20, 30, 40]);
        attempts.clear();
        let freed = evict_window_drain(&mut queue, 64, || false, |at| {
            attempts.push(at);
            (at == 20).then_some(64)
        });
        assert_eq!(attempts, [10, 20]);
        assert_eq!(freed, Evicted { copies: 1, bytes: 64, timed_out: false });
        assert_eq!(queue.into_iter().collect::<Vec<_>>(), [30, 40]);
    }

    #[test]
    fn the_rest_ends_with_its_time() {
        let b = BackOff::new(1_000, 30_000, 20 << 30, false);
        assert!(!b.over(30_999, 20 << 30, 24 << 30, false));
        assert!(b.over(31_000, 20 << 30, 24 << 30, false));
    }

    #[test]
    fn the_rest_ends_when_the_cards_use_rises() {
        let budget = 24u64 << 30;
        let used = 20u64 << 30;
        let b = BackOff::new(0, 30_000, used, false);
        let rise = budget / 100 * RISE_PERCENT;
        assert!(!b.over(10, used + rise - 1, budget, false));
        assert!(b.over(10, used + rise, budget, false));
        // Falling use does not end it.
        assert!(!b.over(10, used / 2, budget, false));
    }

    #[test]
    fn the_rest_ends_when_room_is_refused_after_there_was_some() {
        let b = BackOff::new(0, 30_000, 1, true);
        assert!(!b.over(10, 1, 100, true));
        assert!(b.over(10, 1, 100, false));
        // Refused all along: it waits its time.
        let b = BackOff::new(0, 30_000, 1, false);
        assert!(!b.over(10, 1, 100, false));
    }

    #[test]
    fn the_line_tells_each_part_and_the_sweeps_past_the_budget() {
        assert_eq!(text([[0; 4]; PARTS], 3), None);
        let mut took = [[0u64; 4]; PARTS];
        took[Part::Resource as usize] = [2, 5_000, 3_100, 1];
        took[Part::Whole as usize] = [2, 6_000, 3_600, 1];
        let text = text(took, 3).unwrap();
        assert!(text.contains("2 sweeps, the longest 3.6 ms, 6.0 ms in all, 1 with a walk stopped"), "{text}");
        assert!(text.contains("textures 2x longest 3.1 all 5.0, 1 stopped at the budget"), "{text}");
        assert!(!text.contains("slot eviction"), "{text}");
    }

    #[test]
    fn evict_window_drain_does_not_report_timeout_when_queue_is_exhausted() {
        let mut queue = std::collections::VecDeque::from([10]);
        let mut attempts = Vec::new();
        let res = evict_window_drain(&mut queue, 64, || true, |at| {
            attempts.push(at);
            None
        });
        assert_eq!(attempts, [10]);
        assert_eq!(res, Evicted { copies: 0, bytes: 0, timed_out: false });
        assert!(queue.is_empty());
        assert!(EvictionPass::new().rest_after(true, res.copies, res.timed_out));
    }

    #[test]
    fn backoff_does_not_end_early_when_budget_is_zero_or_small() {
        let b = BackOff::new(1_000, 30_000, 10 << 30, false);
        assert!(!b.over(2_000, 10 << 30, 0, false));
        assert!(!b.over(2_000, 12 << 30, 0, false));
        assert!(!b.over(2_000, 10 << 30, 99, false));
        assert!(b.over(31_000, 10 << 30, 0, false));
    }

    #[test]
    fn walk_every_resumes_across_multiple_deadline_bounded_sweeps() {
        let table: std::collections::BTreeSet<usize> = (0..25usize).map(|i| 100 + i * 4).collect();
        let mut cursor = 0usize;
        let mut visited = Vec::new();
        let mut sweeps = 0usize;
        loop {
            sweeps += 1;
            let mut checks = 0usize;
            let w = walk_every(
                table.range(cursor..).copied(),
                12,
                4,
                || {
                    checks += 1;
                    // Exhaust deadline after 2 clock checks (8 entries) per sweep.
                    checks >= 2
                },
                |k| {
                    visited.push(k);
                    false
                },
            );
            if w.wrapped {
                cursor = 0;
                break;
            }
            assert!(w.timed_out, "sweep {sweeps} should stop on deadline before 12 entries");
            assert_eq!(w.looked, 8);
            cursor = w.resume;
        }
        assert_eq!(sweeps, 4);
        assert_eq!(cursor, 0);
        assert_eq!(visited, table.into_iter().collect::<Vec<_>>());
    }

    #[test]
    fn drain_bounded_stops_on_deadline_and_finishes_remaining_tail_next_sweep() {
        let mut queue: std::collections::VecDeque<usize> = (1..=10).collect();
        let mut seen = Vec::new();

        // Sweep 1: clock expires after 3 items (check_every = 3).
        let (n1, timed_out1) = drain_bounded(&mut queue, 100, 3, || true, |v| seen.push(v));
        assert_eq!((n1, timed_out1), (3, true));
        assert_eq!(seen, [1, 2, 3]);
        assert_eq!(queue.iter().copied().collect::<Vec<_>>(), [4, 5, 6, 7, 8, 9, 10]);

        // Sweep 2: capped by `most = 4` before deadline expires.
        let (n2, timed_out2) = drain_bounded(&mut queue, 4, 3, || false, |v| seen.push(v));
        assert_eq!((n2, timed_out2), (4, false));
        assert_eq!(seen, [1, 2, 3, 4, 5, 6, 7]);

        // Sweep 3: drains remaining 3 items without reporting timeout at exhaustion.
        let (n3, timed_out3) = drain_bounded(&mut queue, 100, 3, || true, |v| seen.push(v));
        assert_eq!((n3, timed_out3), (3, false));
        assert!(queue.is_empty());
        assert_eq!(seen, (1..=10).collect::<Vec<_>>());
    }

    #[test]
    fn sub_budget_never_exceeds_shared_sweep_deadline() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let outer = Deadline::at(t0 + Duration::from_millis(3));
        // Even if a later sub-step starts at t0 + 2.5 ms and asks for 2/3 of 3 ms (= 2 ms),
        // `sub_budget` clamps to `outer` (t0 + 3 ms).
        let clamped = outer.sub_budget(
            t0 + Duration::from_millis(2) + Duration::from_micros(500),
            Duration::from_millis(3),
            2,
            3,
        );
        assert_eq!(clamped, outer);

        let early = outer.sub_budget(t0, Duration::from_millis(3), 1, 3);
        assert_eq!(early, Deadline::at(t0 + Duration::from_millis(1)));
        assert_eq!(
            Deadline::unbounded().sub_budget(t0, Duration::from_millis(3), 1, 2),
            Deadline::unbounded()
        );
    }
}
