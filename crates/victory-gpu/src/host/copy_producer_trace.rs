//! Sample existing upload fence batches without new GPU calls or waits.
//!
//! All times are CPU observations, not DMA times. This records existing
//! boundaries without polling the fence, changing its value or moving work.

use std::{sync::Mutex, time::Instant};

const STRIDE: u64 = 256;
const RING: usize = 32;
const MAX_ROWS: usize = 8;
type Counts = [u64; 8]; // ordered pairs: heap, buffer object, taken, pieces

#[derive(Clone, Copy, Default)]
struct Probe {
    at: u64,
    completed: u64,
}

#[derive(Clone, Copy, Default)]
struct Row {
    fence: u64,
    first_ready: u64,
    last_issued: u64,
    plan_us: u64,
    record_issue_us: u64,
    input_copies: u64,
    fallback_lists: u64,
    lists: u64,
    counts: Counts,
    tile_waits: u64,
    scatter_waits: u64,
    heap_writer_batches: u64,
    heap_writer_after_spin_us: u64,
    signal: u64,
    probes: [Option<Probe>; 2],
    dirty: bool,
}

impl Row {
    fn send(
        &mut self,
        ready: u64,
        planned: u64,
        issued: u64,
        n: usize,
        fallback: bool,
        counts: Counts,
    ) {
        if self.lists == 0 {
            self.first_ready = ready;
        }
        self.last_issued = issued;
        self.plan_us += planned.saturating_sub(ready);
        self.record_issue_us += issued.saturating_sub(planned);
        self.input_copies += n as u64;
        self.fallback_lists += u64::from(fallback);
        self.lists += 1;
        for (total, count) in self.counts.iter_mut().zip(counts) {
            *total += count;
        }
    }

    fn heap_writer_timing(&mut self, elapsed: Option<u64>) {
        if let Some(us) = elapsed {
            self.heap_writer_batches += 1;
            self.heap_writer_after_spin_us += us;
        }
    }

    fn probe(&mut self, queue: usize, completed: u64, at: u64) {
        self.probes[queue] = Some(Probe { at, completed });
        self.dirty = true;
    }

    fn report(self) {
        let probe = |queue: usize| {
            self.probes[queue].map(|p| {
                let status = if p.completed == u64::MAX {
                    "device-removed"
                } else if p.completed >= self.fence {
                    "reached"
                } else {
                    "needs-wait"
                };
                (status, p.at.saturating_sub(self.signal), p.completed)
            })
        };
        tracing::info!(
            fence = self.fence,
            lists = self.lists,
            input_copies = self.input_copies,
            span_fallback_lists = self.fallback_lists,
            copies_bytes_heap_object_taken_pieces = ?self.counts,
            tile_waits = self.tile_waits,
            scatter_waits = self.scatter_waits,
            heap_writer_batches = self.heap_writer_batches,
            heap_writer_after_spin_us = self.heap_writer_after_spin_us,
            copy_send_entry_to_last_execute_return_us = self.last_issued.saturating_sub(self.first_ready),
            summed_plan_us = self.plan_us,
            summed_record_issue_us = self.record_issue_us,
            last_execute_return_to_signal_return_us = self.signal.saturating_sub(self.last_issued),
            graphics = ?probe(crate::queues::GRAPHICS),
            compute = ?probe(crate::queues::COMPUTE),
            "copy producer sample; consumers with an exact fence probe show status, signal-return-to-probe-return us, completed fence (CPU observations, not DMA)"
        );
    }
}

struct State {
    pending: Row,
    rows: [Row; RING],
    unreported_overwrites: u64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            pending: Row::default(),
            rows: [Row::default(); RING],
            unreported_overwrites: 0,
        }
    }
}

fn sampled(fence: u64) -> bool {
    fence % STRIDE == 1
}

fn slot(fence: u64) -> usize {
    (fence / STRIDE % RING as u64) as usize
}

impl State {
    fn pending(&mut self, fence: u64) -> &mut Row {
        if self.pending.fence != fence {
            self.pending = Row {
                fence,
                ..Row::default()
            };
        }
        &mut self.pending
    }

    fn signal(&mut self, fence: u64, at: u64) {
        if self.pending.fence != fence || self.pending.lists == 0 {
            return;
        }
        let mut row = std::mem::take(&mut self.pending);
        row.signal = at;
        row.dirty = true;
        let old = std::mem::replace(&mut self.rows[slot(fence)], row);
        self.unreported_overwrites += u64::from(old.dirty);
    }

    fn probe(&mut self, queue: usize, fence: u64, completed: u64, at: u64) {
        let row = &mut self.rows[slot(fence)];
        if row.fence == fence && fence != 0 {
            row.probe(queue, completed, at);
        }
    }

    fn take_reports(&mut self) -> ([Row; MAX_ROWS], u64) {
        let mut rows = [Row::default(); MAX_ROWS];
        let mut bar = 0;
        let mut count = 0;
        loop {
            let item = self
                .rows
                .iter_mut()
                .filter(|r| r.dirty && r.fence > bar)
                .min_by_key(|r| r.fence);
            let Some(r) = item else { break };
            if count == rows.len() {
                break;
            }
            rows[count] = *r;
            r.dirty = false;
            bar = r.fence;
            count += 1;
        }
        (rows, std::mem::take(&mut self.unreported_overwrites))
    }
}

pub(super) struct Trace {
    epoch: Instant,
    state: Mutex<State>,
}

pub(super) struct Ready<'a> {
    trace: &'a Trace,
    fence: u64,
    at: u64,
}

impl Ready<'_> {
    pub(super) fn now(&self) -> u64 {
        self.trace.now()
    }

    pub(super) fn sent(
        self,
        planned: u64,
        n: usize,
        fallback: bool,
        counts: Counts,
        heap_writer_wait: Option<u64>,
    ) {
        let issued = self.now();
        let mut state = self.trace.lock();
        let row = state.pending(self.fence);
        row.send(self.at, planned, issued, n, fallback, counts);
        row.heap_writer_timing(heap_writer_wait);
    }
}

impl Trace {
    pub(super) fn from_env() -> Option<Box<Self>> {
        (std::env::var("VICTORY_COPY_PRODUCER_TRACE").as_deref() == Ok("1")).then(|| {
            tracing::info!(
                sample_stride = STRIDE,
                samples_retained = RING,
                "copy producer attribution is on; publication capped per frame report; no extra GPU waits or polls"
            );
            Box::new(Self { epoch: Instant::now(), state: Mutex::new(State::default()) })
        })
    }

    fn now(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn ready(&self, fence: u64) -> Option<Ready<'_>> {
        sampled(fence).then(|| Ready {
            trace: self,
            fence,
            at: self.now(),
        })
    }

    pub(super) fn prerequisite(&self, fence: u64, tile: bool) {
        if sampled(fence) {
            let mut state = self.lock();
            let row = state.pending(fence);
            if tile {
                row.tile_waits += 1;
            } else {
                row.scatter_waits += 1;
            }
        }
    }

    pub(super) fn signal(&self, fence: u64) {
        if sampled(fence) {
            let at = self.now();
            self.lock().signal(fence, at);
        }
    }

    pub(super) fn probe(&self, queue: usize, fence: u64, completed: u64) {
        if sampled(fence) {
            let at = self.now();
            self.lock().probe(queue, fence, completed, at);
        }
    }

    pub(super) fn report(&self) {
        let (rows, missing) = self.lock().take_reports();
        if missing != 0 {
            tracing::info!(
                missing,
                "copy producer ring overwrote not-yet-reported observations"
            );
        }
        for r in rows.into_iter().filter(|r| r.fence != 0) {
            r.report();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_copy_batches_to_exact_fence_and_observations() {
        let mut s = State::default();
        let k = 1 + STRIDE;
        let first = s.pending(k);
        first.tile_waits = 1;
        first.send(10, 12, 15, 8, true, [2, 1024, 0, 0, 0, 0, 0, 0]);
        first.heap_writer_timing(Some(3));
        first.send(20, 25, 30, 2, false, [0, 0, 1, 512, 0, 0, 1, 31]);
        first.heap_writer_timing(None);
        s.signal(k - 1, 30);
        assert!(s.rows.iter().all(|r| r.fence == 0));
        s.signal(k, 33);
        s.probe(0, k + STRIDE, k, 38); // wrong fence never attaches
        s.probe(0, k, k - 1, 45);
        s.probe(1, k, k, 57);
        let (r, missing) = s.take_reports();
        let r = r[0];
        assert_eq!(missing, 0);
        assert_eq!(
            (
                r.fence,
                r.tile_waits,
                r.first_ready,
                r.last_issued,
                r.signal
            ),
            (k, 1, 10, 30, 33)
        );
        assert_eq!(
            (
                r.lists,
                r.fallback_lists,
                r.input_copies,
                r.plan_us,
                r.record_issue_us
            ),
            (2, 1, 10, 7, 8)
        );
        assert_eq!(r.counts, [2, 1024, 1, 512, 0, 0, 1, 31]);
        assert_eq!((r.heap_writer_batches, r.heap_writer_after_spin_us), (1, 3));
        assert_eq!(r.probes[0].map(|p| (p.completed, p.at)), Some((k - 1, 45)));
        assert_eq!(r.probes[1].map(|p| (p.completed, p.at)), Some((k, 57)));
        assert_eq!(s.take_reports().0[0].fence, 0);
    }

    #[test]
    fn zero_measured_heap_wait_is_not_an_unrelated_upload() {
        let mut row = Row::default();
        row.heap_writer_timing(None);
        assert_eq!(
            (row.heap_writer_batches, row.heap_writer_after_spin_us),
            (0, 0)
        );
        row.heap_writer_timing(Some(0));
        assert_eq!(
            (row.heap_writer_batches, row.heap_writer_after_spin_us),
            (1, 0)
        );
    }

    #[test]
    fn bounded_publication_and_wrap_cannot_mix_fences() {
        let mut s = State::default();
        for i in 0..=RING {
            let fence = 1 + STRIDE * i as u64;
            assert!(sampled(fence));
            assert!(!sampled(fence + 1));
            s.pending(fence).send(1, 2, 3, 1, false, [0; 8]);
            s.signal(fence, 4);
        }
        s.probe(0, 1, 1, 5); // this sampled fence was overwritten
        assert!(s.rows[slot(1)].probes[0].is_none());
        let (rows, missing) = s.take_reports();
        assert_eq!(missing, 1);
        assert_eq!(
            rows.map(|r| r.fence),
            std::array::from_fn(|i| 1 + STRIDE * (i as u64 + 1))
        );
        assert_eq!(
            s.take_reports().0[0].fence,
            1 + STRIDE * (MAX_ROWS as u64 + 1)
        );
    }
}
