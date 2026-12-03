//! Diagnostics: how long the card itself works on our submissions, by its own
//! timestamps (`VICTORY_CARD_SPANS=1`). The clock of the frame line
//! (`card_clock_line`) counts from the call that sends a submission to the
//! moment a thread of ours wakes behind its last signal: the time the system
//! takes to hand a submission to the card and to report it done is in it, 40
//! times a frame. Here two lists made once, of nothing but a timestamp, stand
//! around each submission.

use std::sync::{Mutex, atomic::{AtomicU64, Ordering}};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::Host;

/// Number of timestamp pairs available for pending submissions.
const SPANS: usize = 512;

/// The stamps of one queue's submissions.
pub(super) struct Spans {
    _allocator: ID3D12CommandAllocator,
    _heap: ID3D12QueryHeap,
    _back: ID3D12Resource,
    /// The mapped results, two a submission.
    data: usize,
    lists: Vec<ID3D12CommandList>,
    ticks_per_ms: f64,
    fence: ID3D12Fence,
    ring: Ring,
    sums: Sums,
}

// SAFETY: free-threaded objects and a mapping only read behind a lock.
unsafe impl Send for Spans {}

/// What the stamps read so far add up to.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Sums {
    /// Submissions, ticks the card worked on them, ticks between them.
    count: u64,
    busy: u64,
    between: u64,
    /// Ticks of the longest one, and the last one's end.
    longest: u64,
    last: u64,
    /// Sampling attempts refused by the ring.
    skipped: u64,
}

/// Reservations occupy the `pending` slots immediately before `next`.
struct Ring {
    fences: [u64; SPANS],
    next: usize,
    pending: usize,
    newest: u64,
}

impl Ring {
    fn new() -> Self {
        Self { fences: [0; SPANS], next: 0, pending: 0, newest: 0 }
    }

    fn take_ready(&mut self, completed: u64, signalled: u64) -> Option<usize> {
        if completed == u64::MAX || self.pending == 0 {
            return None;
        }
        let oldest = (self.next + SPANS - self.pending) % SPANS;
        let fence = self.fences[oldest];
        debug_assert_ne!(fence, 0);
        if fence > completed || fence > signalled {
            return None;
        }
        self.fences[oldest] = 0;
        self.pending -= 1;
        Some(oldest)
    }

    /// Returns the reserved slot and whether its old result needs reading.
    fn reserve(&mut self, completed: u64, signalled: u64, target: u64) -> Option<(usize, bool)> {
        if target == u64::MAX || target <= completed || target <= self.newest || self.newest != signalled {
            return None;
        }
        let slot = self.next;
        let reused = self.pending == SPANS;
        if reused {
            let ready = self.take_ready(completed, signalled)?;
            debug_assert_eq!(ready, slot);
        }
        debug_assert_eq!(self.fences[slot], 0);
        self.fences[slot] = target;
        self.newest = target;
        self.pending += 1;
        self.next = (slot + 1) % SPANS;
        Some((slot, reused))
    }
}

impl Spans {
    /// Both timestamps follow a completed, signalled reservation and the
    /// spans lock prevents the slot from being submitted again while read.
    fn collect(&mut self, slot: usize) {
        // SAFETY: the slot is inside the mapped readback. Its queue fence
        // follows both resolves. The CPU never writes the mapped results.
        let (start, end) = unsafe {
            let at = (self.data as *const u64).add(2 * slot);
            (at.read_volatile(), at.add(1).read_volatile())
        };
        self.sums.add(start, end);
    }
}

impl Sums {
    /// A submission that ran from `start` to `end` (card ticks), after those
    /// before it. The start's stamp may be of before the last one's end: the
    /// part before that end is the last one's.
    fn add(&mut self, start: u64, end: u64) {
        if start == 0 || end < start {
            return;
        }
        let start = start.max(self.last);
        let took = end.saturating_sub(start);
        if self.last != 0 {
            self.between += start - self.last;
        }
        self.count += 1;
        self.busy += took;
        self.longest = self.longest.max(took);
        self.last = end.max(self.last);
    }
}

fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_SPANS").is_some_and(|v| v == "1"))
}

static SPANS_MADE: Mutex<Option<Option<Spans>>> = Mutex::new(None);

// The singleton host sends brackets in queue order. A failed or pending
// signal never publishes its target, even if the fence advances later.
static SIGNALLED: AtomicU64 = AtomicU64::new(0);

/// Called only after the drawing queue accepts the bracket's signal.
pub(super) fn signal_done(target: u64) {
    SIGNALLED.store(target, Ordering::Release);
}

impl Host {
    /// The lists that bracket a drawing queue submission. The caller
    /// sends both lists before signalling `target` on the host fence.
    pub(super) fn span_lists(&self, target: u64) -> Option<[ID3D12CommandList; 2]> {
        if !on() {
            return None;
        }
        let mut made = SPANS_MADE.lock().unwrap_or_else(|e| e.into_inner());
        let spans = made
            .get_or_insert_with(|| {
                self.make_spans()
                    .inspect_err(|e| tracing::warn!(error = %e, "no stamps around submissions"))
                    .ok()
            })
            .as_mut()?;
        let signalled = SIGNALLED.load(Ordering::Acquire);
        // SAFETY: a read-only query of the fence that follows the bracket lists.
        let completed = unsafe { spans.fence.GetCompletedValue() };
        let Some((slot, reused)) = spans.ring.reserve(completed, signalled, target) else {
            spans.sums.skipped += 1;
            return None;
        };
        if reused {
            spans.collect(slot);
        }
        Some([spans.lists[2 * slot].clone(), spans.lists[2 * slot + 1].clone()])
    }

    fn make_spans(&self) -> windows::core::Result<Spans> {
        let device = &self.device;
        // SAFETY: plain object creation; lists of one allocator recorded one
        // after the other.
        unsafe {
            let mut heap: Option<ID3D12QueryHeap> = None;
            device.CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC {
                    Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                    Count: 2 * SPANS as u32,
                    NodeMask: 0,
                },
                &mut heap,
            )?;
            let heap = heap.ok_or_else(windows::core::Error::empty)?;
            let back = self.read_back_buffer(16 * SPANS as u64).ok_or_else(windows::core::Error::empty)?;
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data))?;
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let mut lists = Vec::with_capacity(2 * SPANS);
            for i in 0..2 * SPANS as u32 {
                let list: ID3D12GraphicsCommandList =
                    device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                list.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, i);
                list.ResolveQueryData(&heap, D3D12_QUERY_TYPE_TIMESTAMP, i, 1, &back, u64::from(i) * 8);
                list.Close()?;
                lists.push(list.cast()?);
            }
            Ok(Spans {
                _allocator: allocator,
                _heap: heap,
                _back: back,
                data: data as usize,
                lists,
                ticks_per_ms: self.queue.GetTimestampFrequency()? as f64 / 1000.0,
                fence: self.fence.clone(),
                ring: Ring::new(),
                sums: Sums::default(),
            })
        }
    }
}

/// The GPU timestamps the title was given since the last frame-rate line:
/// how many, how often a later one was 1 ms or more after the one before
/// (written with another submission), and where the first few lie.
static STAMPED: Mutex<(u64, u64, u64, Vec<usize>)> = Mutex::new((0, 0, 0, Vec::new()));

/// The title's GPU timestamp at `at` was given the value `now` (ticks of 10
/// ns).
pub(crate) fn stamped(at: usize, now: u64) {
    if !on() {
        return;
    }
    let mut s = STAMPED.lock().unwrap_or_else(|e| e.into_inner());
    s.0 += 1;
    s.1 += u64::from(now.saturating_sub(s.2) > 100_000);
    s.2 = now;
    if s.3.len() < 64 && !s.3.contains(&at) {
        s.3.push(at);
        tracing::info!(address = format_args!("{at:#x}"), now, "a GPU timestamp of the title");
    }
}

/// The viewports' sizes seen (each said once): whether the title draws its
/// scene at sizes of its choice.
pub(crate) fn viewport(width: u32, height: u32) {
    if !on() || width < 1024 || height < 576 {
        return;
    }
    static SEEN: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() < 200 && !seen.contains(&(width, height)) {
        seen.push((width, height));
        tracing::info!(width, height, "a viewport of the title");
    }
}

/// Collect ready brackets in order before logging this window's totals.
/// Completion can carry older brackets into this window. A gap can span
/// multiple windows and is charged when the following valid bracket arrives.
/// Upload, fetch and other unmeasured work can run between brackets.
pub(super) fn line(_frames: f64) {
    {
        let mut s = STAMPED.lock().unwrap_or_else(|e| e.into_inner());
        if s.0 > 0 {
            tracing::info!(
                "GPU timestamps the title asked for per frame: {:.1}, in {:.1} groups written at one time",
                s.0 as f64 / _frames,
                s.1 as f64 / _frames
            );
        }
        (s.0, s.1) = (0, 0);
    }
    let (sums, ticks_per_ms, pending) = {
        let mut made = SPANS_MADE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(Some(spans)) = made.as_mut() else {
            return;
        };
        if spans.ring.pending != 0 {
            let signalled = SIGNALLED.load(Ordering::Acquire);
            // SAFETY: a read-only query of the fence stored with this ring.
            let completed = unsafe { spans.fence.GetCompletedValue() };
            while let Some(slot) = spans.ring.take_ready(completed, signalled) {
                spans.collect(slot);
            }
        }
        let last = spans.sums.last;
        let sums = std::mem::replace(&mut spans.sums, Sums { last, ..Sums::default() });
        (sums, spans.ticks_per_ms, spans.ring.pending)
    };
    let ms = |ticks: u64| ticks as f64 / ticks_per_ms;
    tracing::info!(
        "GPU submission brackets collected since the previous line: {} valid samples, {:.3} ms inside, \
         {:.3} ms between (includes unmeasured work and idle), longest contribution {:.3} ms, \
         {} sampling attempts skipped, {pending} pending results",
        sums.count,
        ms(sums.busy),
        ms(sums.between),
        ms(sums.longest),
        sums.skipped
    );
}

#[cfg(test)]
mod tests {
    use super::{Ring, SPANS, Sums};

    #[test]
    fn a_completed_bracket_can_be_collected_before_reuse() {
        let mut ring = Ring::new();
        assert_eq!(ring.reserve(0, 0, 1), Some((0, false)));
        assert_eq!(ring.take_ready(1, 0), None);
        assert_eq!(ring.take_ready(0, 1), None);
        assert_eq!(ring.take_ready(1, 1), Some(0));
        assert_eq!(ring.take_ready(1, 1), None);
    }

    #[test]
    fn a_full_ring_defers_reuse_until_the_oldest_bracket_completes() {
        let mut ring = Ring::new();
        for slot in 0..SPANS {
            assert_eq!(ring.reserve(0, slot as u64, slot as u64 + 1), Some((slot, false)));
        }
        let last = SPANS as u64;
        assert_eq!(ring.reserve(0, last, last + 1), None);
        assert_eq!(ring.reserve(1, last, last + 1), Some((0, true)));
        for slot in 1..SPANS {
            assert_eq!(ring.take_ready(last, last), Some(slot));
        }
        assert_eq!(ring.take_ready(last + 1, last), None);
        assert_eq!(ring.take_ready(last + 1, last + 1), Some(0));
        assert_eq!(ring.pending, 0);
    }

    #[test]
    fn an_unconfirmed_reservation_remains_pending_when_the_fence_advances() {
        let mut ring = Ring::new();
        assert_eq!(ring.reserve(0, 0, 5), Some((0, false)));
        assert_eq!(ring.reserve(0, 5, 7), Some((1, false)));
        assert_eq!(ring.take_ready(100, 5), Some(0));
        assert_eq!(ring.take_ready(100, 5), None);
        assert_eq!(ring.reserve(100, 5, 101), None);
        assert_eq!(ring.pending, 1);
    }

    #[test]
    fn loss_and_invalid_targets_do_not_release_slots() {
        let mut ring = Ring::new();
        for (completed, target) in [(0, 0), (0, u64::MAX), (12, 12), (u64::MAX, 12)] {
            assert_eq!(ring.reserve(completed, 0, target), None);
        }
        assert_eq!(ring.reserve(0, 0, 12), Some((0, false)));
        assert_eq!(ring.reserve(0, 12, 11), None);
        assert_eq!(ring.reserve(0, 12, 12), None);
        assert_eq!(ring.take_ready(u64::MAX, 12), None);
        assert_eq!(ring.pending, 1);
    }

    #[test]
    fn submissions_add_up_without_counting_anything_twice() {
        let mut s = Sums::default();
        s.add(100, 150);
        s.add(140, 200); // began before the last one ended
        s.add(260, 270);
        assert_eq!((s.count, s.busy, s.between, s.longest, s.last), (3, 110, 60, 50, 270));
        // Never written, or nonsense: nothing.
        s.add(0, 0);
        s.add(300, 290);
        assert_eq!(s.count, 3);
        // Whole inside the last one.
        s.add(265, 268);
        assert_eq!((s.count, s.busy, s.between), (4, 110, 60));
    }
}
