use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{
    AtomicBool,
    Ordering::{Acquire, Release},
};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use super::Retired;

pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED
        .get_or_init(|| !std::env::var("VICTORY_SWEEP").is_ok_and(|v| matches!(v.trim(), "0" | "off")))
}

fn lag() -> u64 {
    static LAG: OnceLock<u64> = OnceLock::new();
    *LAG.get_or_init(|| {
        std::env::var("VICTORY_BURY_LAG")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(64)
    })
}

thread_local! {
    static SWEEP_RETIRED: RefCell<Option<Vec<Retired>>> = const { RefCell::new(None) };
    static SWEEP_SHADOWS: RefCell<Option<Vec<Vec<Arc<crate::shadow::Shadow>>>>> = const { RefCell::new(None) };
}

struct Deferred {
    /// Wait for this submission, including its copy-back, to finish.
    tag: u64,
    objects: Vec<Retired>,
    shadow_batches: Vec<Vec<Arc<crate::shadow::Shadow>>>,
    shadow_count: usize,
}
impl Deferred {
    fn total_count(&self) -> usize {
        self.objects.len() + self.shadow_count
    }
    fn is_empty(&self) -> bool {
        self.objects.is_empty() && self.shadow_count == 0
    }
}
static PENDING: Mutex<VecDeque<Deferred>> = Mutex::new(VecDeque::new());
static HAS_PENDING: AtomicBool = AtomicBool::new(false);

struct BuryWork {
    objects: Vec<Retired>,
    shadows: Vec<Arc<crate::shadow::Shadow>>,
}

const BURY_MAX_QUEUED_BATCHES: usize = 64;
const BURY_MAX_QUEUED_ITEMS: usize = 65_536;

struct BuryWorkerState {
    queue: VecDeque<BuryWork>,
    queued_items: usize,
    queued_gen: u64,
    done_gen: u64,
    done_waiters: usize,
    sleeping: bool,
    dead: bool,
}

struct BuryWorker {
    state: Mutex<BuryWorkerState>,
    wake: Condvar,
    done: Condvar,
}

static BURY_WORKER: OnceLock<Option<&'static BuryWorker>> = OnceLock::new();

fn bury_worker() -> Option<&'static BuryWorker> {
    *BURY_WORKER.get_or_init(|| {
        let worker: &'static BuryWorker = Box::leak(Box::new(BuryWorker {
            state: Mutex::new(BuryWorkerState {
                queue: VecDeque::new(),
                queued_items: 0,
                queued_gen: 0,
                done_gen: 0,
                done_waiters: 0,
                sleeping: false,
                dead: false,
            }),
            wake: Condvar::new(),
            done: Condvar::new(),
        }));
        let spawn = std::thread::Builder::new()
            .name("victory-sweep-bury".into())
            .spawn(move || {
                struct WorkerExitGuard(&'static BuryWorker);
                impl Drop for WorkerExitGuard {
                    fn drop(&mut self) {
                        let mut st = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.dead = true;
                        self.0.done.notify_all();
                    }
                }
                let _exit = WorkerExitGuard(worker);
                loop {
                    let (work, gen_mark) = {
                        let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
                        while st.queue.is_empty() {
                            st.sleeping = true;
                            st = worker.wake.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                        st.sleeping = false;
                        let item = st.queue.pop_front().expect("checked non-empty");
                        st.queued_items = st
                            .queued_items
                            .saturating_sub(item.objects.len() + item.shadows.len());
                        let target = st.done_gen + 1;
                        (item, target)
                    };
                    if !work.objects.is_empty() {
                        super::drop_retired(work.objects);
                    }
                    drop(work.shadows);
                    let notify = {
                        let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.done_gen = gen_mark;
                        st.done_waiters > 0 || st.done_gen == st.queued_gen
                    };
                    if notify {
                        worker.done.notify_all();
                    }
                }
            });
        match spawn {
            Ok(_) => Some(worker),
            Err(e) => {
                tracing::warn!(error = %e, "sweepfree: failed to spawn victory-sweep-bury; falling back to inline drop");
                None
            }
        }
    })
}

fn enqueue_bury(mut objects: Vec<Retired>, mut shadows: Vec<Arc<crate::shadow::Shadow>>) {
    if objects.is_empty() && shadows.is_empty() {
        return;
    }
    if let Some(worker) = bury_worker() {
        let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
        let incoming = objects.len() + shadows.len();
        if !st.dead
            && st.queue.len() < BURY_MAX_QUEUED_BATCHES
            && st.queued_items < BURY_MAX_QUEUED_ITEMS
        {
            let coalesce_limit = super::retire_release_batch().max(512);
            if let Some(back) = st.queue.back_mut()
                && back.objects.len() + back.shadows.len() + incoming <= coalesce_limit
            {
                if back.objects.is_empty() {
                    std::mem::swap(&mut back.objects, &mut objects);
                } else {
                    back.objects.append(&mut objects);
                }
                if back.shadows.is_empty() {
                    std::mem::swap(&mut back.shadows, &mut shadows);
                } else {
                    back.shadows.append(&mut shadows);
                }
            } else {
                st.queued_gen += 1;
                st.queue.push_back(BuryWork { objects, shadows });
            }
            st.queued_items = st.queued_items.saturating_add(incoming);
            if st.sleeping {
                st.sleeping = false;
                worker.wake.notify_one();
            }
            return;
        }
    }
    if !objects.is_empty() {
        super::drop_retired(objects);
    }
    drop(shadows);
}

fn flush_bury_worker() {
    if let Some(Some(worker)) = BURY_WORKER.get() {
        let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
        let target = st.queued_gen;
        if st.done_gen < target && !st.dead {
            st.done_waiters += 1;
            while st.done_gen < target && !st.dead {
                st = worker.done.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            st.done_waiters -= 1;
        }
    }
}

/// Capture a batch of already-typed retirements from this thread's sweep.
/// Returns the untouched vector when no sweep is active on this thread.
pub(super) fn capture_retired_batch(mut items: Vec<Retired>) -> Vec<Retired> {
    let _ = SWEEP_RETIRED.try_with(|retired| {
        if let Some(retired) = retired.borrow_mut().as_mut() {
            retired.append(&mut items);
        }
    });
    items
}

/// Capture retirements from this thread's sweep before the normal
/// retirement path can drop them or hand them to the reaper.
pub(super) fn capture<T: 'static>(object: T) -> Option<T> {
    let mut object = Some(object);
    let _ = SWEEP_RETIRED.try_with(|retired| {
        if let Some(retired) = retired.borrow_mut().as_mut() {
            let taken = object.take().expect("the object being retired");
            if std::any::TypeId::of::<T>() == std::any::TypeId::of::<windows::Win32::Graphics::Direct3D12::ID3D12Resource>() {
                let mut slot = Some(taken);
                let resource = (&mut slot as &mut dyn std::any::Any)
                    .downcast_mut::<Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource>>()
                    .and_then(Option::take)
                    .unwrap();
                retired.push(Retired::Resource(resource));
            } else {
                retired.push(Retired::Other(Box::new(taken)));
            }
        }
    });
    object
}

impl super::Host {
    /// All the sweep's shadows wait for the same tag. Capture them in a typed
    /// lane (zero per-shadow boxing) so burial can split large shadow sweeps
    /// incrementally against [`super::retire_release_batch`] instead of dropping
    /// thousands of WDDM allocations on one frame.
    pub(crate) fn retire_idle_shadows(shadows: Vec<Arc<crate::shadow::Shadow>>) {
        if shadows.is_empty() {
            return;
        }
        let mut shadows = Some(shadows);
        let _ = SWEEP_SHADOWS.try_with(|slot| {
            if let Some(batches) = slot.borrow_mut().as_mut() {
                batches.push(shadows.take().expect("the shadow batch being retired"));
            }
        });
        if let Some(shadows) = shadows {
            shadows.into_iter().for_each(super::retire);
        }
    }
}

#[cfg(test)]
fn retire_idle_batch<T: Send + Sync + 'static>(shadows: Vec<Arc<T>>, retire: impl FnMut(Arc<T>)) {
    // Outside a captured sweep, preserve each object's normal fence check,
    // retirement count and target-view invalidation.
    if let Some(shadows) = capture(shadows) {
        shadows.into_iter().for_each(retire);
    }
}

/// Runs under the submission lock. The sweep's own idle and reference
/// checks still apply. After unlinking the objects, keep them alive behind
/// the current flights and the extra submission lag.
pub(super) fn sweep() {
    struct SweepResetGuard;
    impl Drop for SweepResetGuard {
        fn drop(&mut self) {
            let _ = SWEEP_RETIRED.try_with(|r| *r.borrow_mut() = None);
            let _ = SWEEP_SHADOWS.try_with(|s| *s.borrow_mut() = None);
        }
    }
    SWEEP_RETIRED.with(|retired| *retired.borrow_mut() = Some(Vec::new()));
    SWEEP_SHADOWS.with(|shadows| *shadows.borrow_mut() = Some(Vec::new()));
    let _reset = SweepResetGuard;
    super::sweep();
    let objects =
        SWEEP_RETIRED.with(|retired| retired.borrow_mut().take().expect("the sweep's objects"));
    let shadow_batches =
        SWEEP_SHADOWS.with(|shadows| shadows.borrow_mut().take().expect("the sweep's shadows"));
    let shadow_count: usize = shadow_batches.iter().map(Vec::len).sum();
    if objects.is_empty() && shadow_count == 0 {
        return;
    }
    let tag = super::started().saturating_add(lag());
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    pending.push_back(Deferred {
        tag,
        objects,
        shadow_batches,
        shadow_count,
    });
    HAS_PENDING.store(true, Release);
}

/// Take fence-complete batches under the lock and hand them to the background
/// bury worker, capped per burial to [`super::retire_release_batch`] (smoothly
/// ramped under memory pressure instead of snapping to `usize::MAX` on brief
/// GPU-idle gaps).
pub(super) fn bury(finished: u64) {
    bury_inner(finished, false);
}

/// Unbounded synchronous burial for settle/shutdown points: drains every
/// fence-complete sweep batch inline and waits for any queued worker drops.
pub(super) fn bury_all(finished: u64) {
    flush_bury_worker();
    bury_inner(finished, true);
}

fn bury_inner(finished: u64, unbounded: bool) {
    if !HAS_PENDING.load(Acquire) {
        return;
    }
    let batch_cap = super::retire_release_batch();
    let (due_objects, due_shadows) = {
        let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        let cap = if unbounded || batch_cap == 0 {
            usize::MAX
        } else {
            // Only count objects whose fences have already completed; future
            // un-due batches cannot trigger premature burial acceleration.
            let due_count: usize = pending
                .iter()
                .take_while(|b| b.tag <= finished)
                .map(Deferred::total_count)
                .sum();
            if due_count > batch_cap && super::bypass_retire_batch(due_count) {
                batch_cap
                    .saturating_mul(4)
                    .max(due_count / 4)
                    .min(batch_cap.saturating_mul(8))
            } else {
                batch_cap
            }
        };
        let due = take_due_sweeps(&mut pending, finished, cap);
        HAS_PENDING.store(!pending.is_empty(), Release);
        due
    };
    if unbounded {
        if !due_objects.is_empty() {
            super::drop_retired(due_objects);
        }
        drop(due_shadows);
    } else {
        enqueue_bury(due_objects, due_shadows);
    }
}

/// Drains up to `cap` retired objects and shadows from fence-complete sweep
/// batches in FIFO order. Large object or shadow batches are split from the
/// tail in place (O(room), zero memmove) so one huge sweep never drops tens of
/// thousands of COM/WDDM objects on a single frame.
fn take_due_sweeps(
    pending: &mut VecDeque<Deferred>,
    finished: u64,
    cap: usize,
) -> (Vec<Retired>, Vec<Arc<crate::shadow::Shadow>>) {
    let mut due_objects = Vec::new();
    let mut due_shadows = Vec::new();
    let mut taken = 0usize;
    while let Some(front) = pending.front_mut() {
        if front.tag > finished {
            break;
        }
        let mut room = cap.saturating_sub(taken);
        if room == 0 {
            break;
        }
        if !front.objects.is_empty() {
            if front.objects.len() <= room {
                taken += front.objects.len();
                room -= front.objects.len();
                if due_objects.is_empty() {
                    std::mem::swap(&mut due_objects, &mut front.objects);
                } else {
                    due_objects.append(&mut front.objects);
                }
            } else {
                let split_at = front.objects.len() - room;
                due_objects.reserve(room);
                due_objects.extend(front.objects.drain(split_at..));
                break;
            }
        }
        while room > 0 && front.shadow_count > 0 {
            let Some(last) = front.shadow_batches.last_mut() else {
                front.shadow_count = 0;
                break;
            };
            if last.is_empty() {
                front.shadow_batches.pop();
                continue;
            }
            if last.len() <= room {
                let n = last.len();
                taken += n;
                room -= n;
                front.shadow_count -= n;
                if let Some(mut batch) = front.shadow_batches.pop() {
                    if due_shadows.is_empty() {
                        due_shadows = batch;
                    } else {
                        due_shadows.append(&mut batch);
                    }
                }
            } else {
                let split_at = last.len() - room;
                due_shadows.reserve(room);
                due_shadows.extend(last.drain(split_at..));
                front.shadow_count -= room;
                taken += room;
                room = 0;
            }
        }
        if front.is_empty() {
            pending.pop_front();
        } else {
            break;
        }
    }
    (due_objects, due_shadows)
}

#[cfg(test)]
mod idle_sweep_tests {
    use super::*;

    #[test]
    fn one_capture_keeps_every_window_alive_until_burial() {
        let windows = vec![Arc::new(1), Arc::new(2)];
        let weak: Vec<_> = windows.iter().map(Arc::downgrade).collect();
        SWEEP_RETIRED.with(|slot| {
            assert!(slot.replace(Some(Vec::new())).is_none());
            retire_idle_batch(windows, |_| panic!("bypassed sweep capture"));
            let captured = slot.take().unwrap();
            assert_eq!(captured.len(), 1);
            assert!(weak.iter().all(|w| w.strong_count() == 1));
            drop(captured);
            assert!(weak.iter().all(|w| w.strong_count() == 0));
        });
    }

    #[test]
    fn uncaptured_sweep_retires_each_window_normally() {
        let mut retired = Vec::new();
        retire_idle_batch(vec![Arc::new(1), Arc::new(2)], |window| retired.push(*window));
        assert_eq!(retired, [1, 2]);
    }

    #[test]
    fn due_sweeps_respect_batch_cap_and_split_large_batches() {
        let mut pending = VecDeque::from([
            Deferred {
                tag: 5,
                objects: (0..3).map(|i| Retired::Other(Box::new(i))).collect(),
                shadow_batches: Vec::new(),
                shadow_count: 0,
            },
            Deferred {
                tag: 6,
                objects: (3..8).map(|i| Retired::Other(Box::new(i))).collect(),
                shadow_batches: Vec::new(),
                shadow_count: 0,
            },
            Deferred {
                tag: 10,
                objects: vec![Retired::Other(Box::new(99))],
                shadow_batches: Vec::new(),
                shadow_count: 0,
            },
        ]);
        let (first, first_shadows) = take_due_sweeps(&mut pending, 6, 5);
        assert_eq!(first.len(), 5);
        assert!(first_shadows.is_empty());
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].tag, 6);
        assert_eq!(pending[0].objects.len(), 3);
        let (second, second_shadows) = take_due_sweeps(&mut pending, 6, 5);
        assert_eq!(second.len(), 3);
        assert!(second_shadows.is_empty());
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].tag, 10);
    }
}
