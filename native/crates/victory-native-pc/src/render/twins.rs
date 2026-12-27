//! What the processor writes for the card where it cannot write the card's memory in place: without Resizable BAR ([`super::space::in_place`]).
//!
//! Then a heap of the title's space lies on the card alone, and has a twin of the same size in ordinary memory. The processor writes there, and says
//! which bytes ([`Twins::written`]). Before the next lists go to any queue, those bytes are copied to the card by a queue that does nothing else, and
//! the lists' queue waits for it on the card ([`Twins::before`]): so every list finds what was written before it was sent, as it does in place.
//!
//! The twin is not a ring: a second write to the same bytes may overtake the copy of the first. That is right for the reason writing in place is: the
//! engine never writes what a list in flight still reads.
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering::Acquire, Ordering::Relaxed, Ordering::Release};
use std::sync::{Mutex, MutexGuard};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use crate::d3d::err;

struct Twin {
    /// The heap on the card as one buffer, and the ordinary memory.
    card: ID3D12Resource,
    own: ID3D12Resource,
    /// Where in the ordinary memory the twin begins.
    skip: usize,
    len: usize,
}

/// A list of copies on its way, with what it reads and writes.
struct Sent {
    value: u64,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    _of: Vec<ID3D12Resource>,
}

pub(super) struct Twins {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    /// By where the processor finds the ordinary memory.
    all: Mutex<BTreeMap<usize, Twin>>,
    /// Bytes written since the last lists: the first one's place and the one behind the last.
    fresh: Mutex<Vec<(usize, usize)>>,
    /// (One batch after the other, and the fence's values go up.)
    sent: Mutex<VecDeque<Sent>>,
    told: AtomicU64,
    copies: AtomicU64,
    bytes: AtomicU64,
    waits: AtomicU64,
}

// SAFETY: D3D12 queues, fences and resources are free-threaded; allocators and lists are used under a lock.
unsafe impl Send for Twins {}
// SAFETY: as above.
unsafe impl Sync for Twins {}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Stretches that touch or overlap become one. (No byte in between is copied: the card may have written it.)
fn joined(mut all: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    all.sort_unstable();
    let mut whole: Vec<(usize, usize)> = Vec::with_capacity(all.len());
    for (from, to) in all {
        match whole.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => whole.push((from, to)),
        }
    }
    whole
}

impl Twins {
    pub(super) fn new(device: &ID3D12Device) -> Result<Twins, String> {
        // SAFETY: plain creations.
        let (queue, fence) = unsafe {
            let desc = D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_COPY, ..Default::default() };
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&desc).map_err(err("the queue for what is written"))?;
            (queue, device.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(err("its fence"))?)
        };
        let none = || AtomicU64::new(0);
        Ok(Twins {
            device: device.clone(),
            queue,
            fence,
            all: Mutex::default(),
            fresh: Mutex::default(),
            sent: Mutex::default(),
            told: none(),
            copies: none(),
            bytes: none(),
            waits: none(),
        })
    }

    /// `cpu` is where the processor finds the byte `skip` of `own`, for as long as the twin is known here.
    pub(super) fn add(&self, cpu: usize, card: ID3D12Resource, own: ID3D12Resource, skip: usize, len: usize) {
        lock(&self.all).insert(cpu, Twin { card, own, skip, len });
    }

    /// The heap goes. (What is still copied for it keeps its memory until that is done.)
    pub(super) fn gone(&self, cpu: usize) {
        lock(&self.all).remove(&cpu);
    }

    /// The processor wrote some bytes of a twin, all in one.
    pub(super) fn written(&self, cpu: usize, len: usize) {
        if len == 0 {
            return;
        }
        let mut fresh = lock(&self.fresh);
        match fresh.last_mut() {
            Some(last) if last.1 == cpu => last.1 += len,
            _ => fresh.push((cpu, cpu + len)),
        }
    }

    /// Sends the copies of all that was written so far.
    fn tell(&self) -> Result<(), String> {
        let mut sent = lock(&self.sent);
        let fresh = std::mem::take(&mut *lock(&self.fresh));
        if fresh.is_empty() {
            return Ok(());
        }
        let done = self.done();
        let old = sent.front().is_some_and(|s| s.value <= done).then(|| sent.pop_front()).flatten();
        // SAFETY: plain creations; an old list and its allocator are begun anew only when the card is through with them.
        let (allocator, list) = unsafe {
            match old {
                Some(Sent { allocator, list, .. }) => {
                    allocator.Reset().map_err(err("the copies' memory"))?;
                    list.Reset(&allocator, None).map_err(err("the copies' list"))?;
                    (allocator, list)
                }
                None => {
                    let a: ID3D12CommandAllocator =
                        self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY).map_err(err("memory for copies"))?;
                    let l: ID3D12GraphicsCommandList =
                        self.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &a, None).map_err(err("a list for copies"))?;
                    (a, l)
                }
            }
        };
        let (mut of, mut bytes, mut copies) = (Vec::<ID3D12Resource>::new(), 0, 0);
        {
            let all = lock(&self.all);
            for (mut from, to) in joined(fresh) {
                // (Two twins may lie side by side for the processor.)
                while from < to {
                    let Some((&base, twin)) = all.range(..=from).next_back().filter(|(base, t)| from < *base + t.len) else {
                        // (Its heap is gone, and with it whoever would read this. Another may begin behind it.)
                        let Some((&next, _)) = all.range(from..to).next() else { break };
                        from = next;
                        continue;
                    };
                    let (at, n) = (from - base, to.min(base + twin.len) - from);
                    // SAFETY: inside both buffers, which `of` keeps until the card is through.
                    unsafe { list.CopyBufferRegion(&twin.card, at as u64, &twin.own, (twin.skip + at) as u64, n as u64) };
                    if of.last().is_none_or(|last| last.as_raw() != twin.own.as_raw()) {
                        of.extend([twin.card.clone(), twin.own.clone()]);
                    }
                    (bytes, copies, from) = (bytes + n as u64, copies + 1, from + n);
                }
            }
        }
        let value = self.told.load(Relaxed) + 1;
        // SAFETY: a closed list of ours on our queue.
        unsafe {
            list.Close().map_err(err("the copies' list"))?;
            self.queue.ExecuteCommandLists(&[Some(list.cast().map_err(err("the copies' list"))?)]);
            self.queue.Signal(&self.fence, value).map_err(err("the copies' signal"))?;
        }
        sent.push_back(Sent { value, allocator, list, _of: of });
        // (What the card is through with keeps no heap alive, but for its memory for lists.)
        sent.iter_mut().take_while(|s| s.value <= done).for_each(|s| s._of.clear());
        self.told.store(value, Release);
        self.copies.fetch_add(copies, Relaxed);
        self.bytes.fetch_add(bytes, Relaxed);
        Ok(())
    }

    fn done(&self) -> u64 {
        // SAFETY: a plain query.
        unsafe { self.fence.GetCompletedValue() }
    }

    /// Lists sent to `queue` from now on find everything that was written before.
    pub(super) fn before(&self, queue: &ID3D12CommandQueue) -> Result<(), String> {
        self.tell()?;
        let n = self.told.load(Acquire);
        if self.done() >= n {
            return Ok(());
        }
        self.waits.fetch_add(1, Relaxed);
        // SAFETY: a queue of the same device; the signal for the value is on ours already.
        unsafe { queue.Wait(&self.fence, n) }.map_err(err("a wait for what was written"))
    }

    /// Waits until the card is through with every copy.
    pub(super) fn settle(&self) {
        let n = self.told.load(Acquire);
        if self.done() < n {
            // SAFETY: our fence; without an event the call returns when it has come so far.
            let _ = unsafe { self.fence.SetEventOnCompletion(n, Default::default()) };
        }
    }

    pub(super) fn line(&self) -> String {
        let n = |v: &AtomicU64| v.load(Relaxed);
        format!(
            "; no Resizable BAR: {} MiB in {} copies behind {} signals, {} waits for them, {} twins",
            n(&self.bytes) >> 20,
            n(&self.copies),
            n(&self.told),
            n(&self.waits),
            lock(&self.all).len()
        )
    }
}

impl Drop for Twins {
    fn drop(&mut self) {
        self.settle();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_was_written_is_copied_and_neighbours_go_together() {
        assert_eq!(joined(vec![(40, 50), (10, 20), (20, 30), (12, 15), (31, 35), (45, 60)]), [(10, 30), (31, 35), (40, 60)]);
        assert!(joined(Vec::new()).is_empty());
    }
}
