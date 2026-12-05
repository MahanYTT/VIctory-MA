//! The heap buffer pass's refreshes put in the order lists are submitted,
//! not the order they were translated (`VICTORY_THIN_HEAP_ORDER`, on unless `0`, with thin
//! lists, `crate::list::thin`).
//!
//! The pass over the heap's buffer views (`crate::draw::State::heap_buffers`)
//! runs once a frame, in the first list translated that frame with a shader
//! that picks buffers by index. It records refreshes of the host copies the
//! heap's buffer views show as steps of that list; their bytes are taken from
//! title memory when that list is submitted (`HostList::run_deferred`, the
//! submission's batch). Lists translated after it in the same frame skip the
//! pass and record none of their own. With thin lists such a list can be
//! submitted before the pass's list: it runs on host copies the pass has not
//! brought up to date (last frame's bytes, or none for a copy first made by
//! the pass), e.g. a material palette read by index, all characters black.
//!
//! So the refreshes a pass finds are also queued here, and each submission
//! first claims what is queued, as steps in front of its first list's
//! ([`take_into`]). The same guard as the texture pass's uploads
//! (`crate::texture::hoist`): a pass opens it before it marks the frame's
//! pass done and holds it until its refreshes are queued (on the thread that
//! does the pass aside, `crate::host::aside`); a list can only skip the pass
//! after that mark, and is translated whole before it is submitted, so its
//! submission waits for the pass (at most `VICTORY_THIN_HEAP_WAIT_US`, or
//! `VICTORY_THIN_UPLOAD_WAIT_US`, default 250 µs) and claims its refreshes
//! ahead of it. The pass's own list keeps its steps: claimed by an earlier
//! submission, they run twice (only pages written since are copied again
//! where memory is write-watched).

use super::*;
use crate::texture::hoist::{Hoist, Open};
use std::sync::atomic::AtomicU64;
use std::time::Duration;

/// Default cap for waiting on an in-flight heap buffer pass (250 µs).
/// `heap_buffer_pass` runs asynchronously on `victory-aside` (often 2–12 ms);
/// keeping the submit-thread wait tightly bounded prevents multi-millisecond
/// submission stalls while still catching nearly-finished passes.
const DEFAULT_WAIT_US: u64 = 250;

/// The refreshes one pass found.
pub(crate) struct Pass {
    refreshes: Vec<aside::Refresh>,
}

static QUEUED: Hoist<Pass> = Hoist::new();

/// Whether `VICTORY_THIN_HEAP_ORDER` is on (unless `0`; thin lists or not).
fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_THIN_HEAP_ORDER").is_none_or(|v| v != "0"))
}

/// How long a submission waits at most for an in-flight heap buffer pass
/// (`VICTORY_THIN_HEAP_WAIT_US`, falling back to `VICTORY_THIN_UPLOAD_WAIT_US`,
/// 250 µs when neither is set).
fn wait_limit() -> Duration {
    static US: OnceLock<u64> = OnceLock::new();
    Duration::from_micros(*US.get_or_init(|| {
        std::env::var("VICTORY_THIN_HEAP_WAIT_US")
            .or_else(|_| std::env::var("VICTORY_THIN_UPLOAD_WAIT_US"))
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEFAULT_WAIT_US)
    }))
}

/// Whether the heap buffer pass's refreshes are claimed by the next
/// submission: asked, and lists are thin.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = wanted() && crate::list::thin::on();
        if on {
            tracing::info!(
                limit_us = wait_limit().as_micros() as u64,
                "thin lists: the heap buffer pass's refreshes are claimed by the next submission, ahead of its lists \
                 (VICTORY_THIN_HEAP_ORDER)"
            );
        }
        on
    })
}

/// Taken before the pass marks the frame's pass done; held until its
/// refreshes are queued ([`push`]), on whatever thread does the pass.
pub(crate) fn open() -> Open<'static, Pass> {
    QUEUED.open_detached()
}

/// Counts since the last five-second line: passes queued, their ranges,
/// passes claimed, ranges claimed, bytes of them, takes that waited, wait
/// µs, longest wait µs, timeouts.
static STATS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];

/// What a pass found, queued for the next submission; `open` ends after.
pub(crate) fn push(open: Open<'static, Pass>, refreshes: &[aside::Refresh]) {
    let refreshes: Vec<aside::Refresh> = refreshes.iter().filter(|(_, from, to)| to > from).cloned().collect();
    if !refreshes.is_empty() {
        STATS[0].fetch_add(1, Ordering::Relaxed);
        STATS[1].fetch_add(refreshes.len() as u64, Ordering::Relaxed);
        QUEUED.push(Pass { refreshes });
    }
    drop(open);
}

/// Coalesces overlapping or duplicate `(from, to)` ranges per host copy when
/// multiple passes accumulate before a submission claims them. Single-pass
/// claims skip sorting entirely and move ranges directly.
fn coalesce_ranges<S>(mut passes: Vec<Vec<(S, u64, u64)>>, key_of: impl Fn(&S) -> usize) -> Vec<(S, u64, u64)> {
    if passes.len() <= 1 {
        let Some(mut single) = passes.pop() else {
            return Vec::new();
        };
        single.retain(|(_, from, to)| to > from);
        return single;
    }
    let total: usize = passes.iter().map(Vec::len).sum();
    let mut all: Vec<(usize, S, u64, u64)> = Vec::with_capacity(total);
    for pass in passes {
        for (shadow, from, to) in pass {
            if to > from {
                all.push((key_of(&shadow), shadow, from, to));
            }
        }
    }
    all.sort_unstable_by_key(|&(k, _, from, to)| (k, from, to));
    let mut merged: Vec<(S, u64, u64)> = Vec::with_capacity(all.len());
    let mut prev_key: Option<usize> = None;
    for (k, shadow, from, to) in all {
        if prev_key == Some(k)
            && let Some(last) = merged.last_mut()
            && from <= last.2
        {
            if to > last.2 {
                last.2 = to;
            }
            continue;
        }
        prev_key = Some(k);
        merged.push((shadow, from, to));
    }
    merged
}

/// Moves the ranges from `passes` into `Step::Refresh` entries without
/// re-cloning each `Arc<Shadow>`, coalescing duplicates across multiple passes.
fn steps(passes: Vec<Pass>) -> (Vec<Step>, u64) {
    let raw: Vec<Vec<aside::Refresh>> = passes.into_iter().map(|p| p.refreshes).collect();
    let ranges = coalesce_ranges(raw, |shadow| std::sync::Arc::as_ptr(shadow) as usize);
    let mut bytes = 0u64;
    let mut steps = Vec::with_capacity(ranges.len());
    for (shadow, from, to) in ranges {
        bytes += to - from;
        steps.push(Step::Refresh(shadow, from as usize, (to - from) as usize));
    }
    (steps, bytes)
}

/// At a submission, under its lock, before anything looks at its steps:
/// what passes queued (waiting for those this submission's lists may have
/// skipped) goes in front of `first`'s steps.
pub(crate) fn take_into(first: &HostList) {
    let taken = QUEUED.take(wait_limit());
    let us = taken.waited.as_micros() as u64;
    if us > 0 {
        STATS[5].fetch_add(1, Ordering::Relaxed);
        STATS[6].fetch_add(us, Ordering::Relaxed);
        STATS[7].fetch_max(us, Ordering::Relaxed);
    }
    STATS[8].fetch_add(u64::from(taken.timed_out), Ordering::Relaxed);
    if taken.items.is_empty() {
        return;
    }
    let pass_count = taken.items.len() as u64;
    let (mut steps, bytes) = steps(taken.items);
    if steps.is_empty() {
        return;
    }
    STATS[2].fetch_add(pass_count, Ordering::Relaxed);
    STATS[3].fetch_add(steps.len() as u64, Ordering::Relaxed);
    STATS[4].fetch_add(bytes, Ordering::Relaxed);
    let copies = &mut first.deferred().copies;
    if copies.is_empty() {
        *copies = steps;
    } else {
        steps.append(copies);
        *copies = steps;
    }
}

/// The five-second line (when on).
pub(crate) fn line() {
    if !on() {
        return;
    }
    let [passes, ranges, claimed, moved, bytes, waits, wait_us, longest, timeouts] =
        STATS.each_ref().map(|s| s.swap(0, Ordering::Relaxed));
    tracing::info!(
        "thin heap order: {passes} heap buffer passes queued ({ranges} ranges), {claimed} claimed ahead by a submission: \
         {moved} ranges, {:.1} MB; waited for passes {waits} times, {wait_us} us in all, longest {longest} us, {timeouts} \
         timeouts",
        bytes as f64 / 1e6
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesce_single_pass_filters_empty_and_preserves_order() {
        let passes = vec![vec![(2usize, 100, 200), (1usize, 50, 50), (1usize, 0, 64)]];
        let out = coalesce_ranges(passes, |&id| id);
        assert_eq!(out, vec![(2, 100, 200), (1, 0, 64)]);
    }

    #[test]
    fn coalesce_multiple_passes_merges_overlapping_and_adjacent_ranges() {
        let passes = vec![
            vec![(1usize, 0, 100), (2usize, 500, 600), (1usize, 300, 400)],
            vec![(1usize, 50, 150), (1usize, 150, 200), (2usize, 500, 600), (3usize, 10, 10)],
        ];
        let out = coalesce_ranges(passes, |&id| id);
        assert_eq!(out, vec![(1, 0, 200), (1, 300, 400), (2, 500, 600)]);
    }

    #[test]
    fn coalesce_empty_passes_returns_empty() {
        let out = coalesce_ranges::<usize>(Vec::new(), |&id| id);
        assert!(out.is_empty());
    }
}
