//! Off-thread D3D12 command-list recording and descriptor translation.
//!
//! Profiling of the title's parallel subrender threads shows Phase 1 (`lighting`)
//! is single-threaded (~9.9 ms CPU) and finishes last in ~98% of frames while
//! other cores sit idle: the title thread alternates between game-engine work
//! and our descriptor-table translation (`draw::State::bind`, `table_lists`,
//! `host.make`) + host `ID3D12GraphicsCommandList` calls.
//!
//! When `VICTORY_OFFTHREAD_RECORD` is active (default on `>= 12` logical CPUs
//! when `VICTORY_PHASE_AUDIT` is off; `0`/`off` disables, `1`/`on` forces on),
//! graphics and compute command lists capture compact commands plus immutable
//! transient descriptor `[u64; 4]` snapshots on the title thread and push
//! batches (`BATCH_FLUSH_CMDS = 64`) to a work-stealing pool of dedicated host
//! recording workers (`victory-record-{i}`, `VICTORY_OFFTHREAD_WORKERS`, default
//! `(cores / 4).clamp(2, 6)`). On dual-CCD X3D systems `placement::record_thread`
//! places those workers onto CCD1 (non-`better` fast cores) and leaves them
//! unbound on uniform / hybrid CPUs.
//!
//! Safety & ordering invariants:
//! - At most one worker executes commands for a given `List` at any instant
//!   (`RecorderInner::working`), preserving strict single-list FIFO order.
//! - TLS values belonging to the calling title thread (`tablefill::noted`,
//!   `rootsize::bound`, `cardzones::current_scope`) and transient descriptor
//!   table slots (`descriptor::snapshot_view_table`) are captured synchronously
//!   on the title thread before enqueueing.
//! - `close()` enqueues `Cmd::Close` asynchronously without stalling the title
//!   thread; `detach`, `detach_parts`, `cut_list`, `with_recording`, `reset`,
//!   `Drop`, and any non-batched fallback call `flush_and_wait` first so all
//!   queued batches drain before `HostList` or `draw::State` is touched.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;

use crate::draw::{IndexView, VertexView};

/// Flush a batch from the title thread once it reaches this many commands.
pub(crate) const BATCH_FLUSH_CMDS: usize = 64;

/// Maximum recycled `Batch` buffers retained per `Recorder` and `BATCH_KEEP` byte cap.
const BATCH_POOL_CAP: usize = 8;
const MAX_KEEP_LEN: usize = 512;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Cmd {
    Reset { pipeline: usize },
    Close,
    SetPipeline { pipeline: usize },
    Topology { topology: u32 },
    Viewports { start: u32, len: u32 },
    Scissors { start: u32, len: u32 },
    BlendFactor { some: bool, idx: u32 },
    StencilRef { reference: u32 },
    DepthBounds { min: f32, max: f32 },
    QuadMask { mask: u64 },
    Heaps { count: u8, h0: usize, h1: usize },
    Table { compute: bool, slot: u32, handle: u64, noted: Option<u64>, snap_start: u32, snap_len: u32 },
    Constant1 { compute: bool, slot: u32, offset: u32, value: u32 },
    Constants { compute: bool, slot: u32, offset: u32, start: u32, len: u32 },
    View { compute: bool, slot: u32, address: u64, size: u64 },
    IndexBuffer { has: bool, view: IndexView },
    VertexBuffers { start: u32, clear_count: u32, slice_start: u32, slice_len: u32 },
    Targets { start: u32, len: u32, depth: u64 },
    UploadBlock { start: u64, len: u64 },
    Draw { vertices: u32, instances: u32, first: u32, first_instance: u32 },
    DrawIndexed { indices: u32, instances: u32, first: u32, base: i32, first_instance: u32 },
    Dispatch { x: u32, y: u32, z: u32, threads: bool },
    DispatchMesh { x: u32 },
    ExecuteIndirect { signature: usize, kind: u32, stride: u32, max: u32, address: u64, counter: Option<u64>, counted: bool },
    ResourceBarrier { start: u32, len: u32 },
    ClearRtv { handle: u64, color: [f32; 4], rect_start: u32, rect_len: u32 },
    ClearDsv { handle: u64, flags: u32, depth: f32, stencil: u8, rect_start: u32, rect_len: u32 },
    BeginQuery { heap: usize, kind: u32, index: u32 },
    EndQuery { heap: usize, kind: u32, index: u32 },
    SyncWait { flags: u32, control: u32 },
    CardScope(Option<&'static str>),
}

/// Compact command batch and backing slice arenas recycled across flushes.
#[derive(Default)]
pub(crate) struct Batch {
    pub(crate) cmds: Vec<Cmd>,
    pub(crate) u32s: Vec<u32>,
    pub(crate) u64s: Vec<u64>,
    pub(crate) floats: Vec<[f32; 4]>,
    pub(crate) viewports: Vec<D3D12_VIEWPORT>,
    pub(crate) rects: Vec<RECT>,
    pub(crate) vertex_views: Vec<VertexView>,
    pub(crate) barriers: Vec<crate::list::Barrier>,
    pub(crate) records: Vec<[u64; 4]>,
    last_scope: Option<Option<&'static str>>,
}

fn clear_vec<T>(v: &mut Vec<T>) {
    v.clear();
    if v.capacity() > MAX_KEEP_LEN {
        v.shrink_to(MAX_KEEP_LEN);
    }
}

impl Batch {
    pub(crate) fn clear(&mut self) {
        clear_vec(&mut self.cmds);
        clear_vec(&mut self.u32s);
        clear_vec(&mut self.u64s);
        clear_vec(&mut self.floats);
        clear_vec(&mut self.viewports);
        clear_vec(&mut self.rects);
        clear_vec(&mut self.vertex_views);
        clear_vec(&mut self.barriers);
        clear_vec(&mut self.records);
        self.last_scope = None;
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.cmds.is_empty()
    }

    #[inline]
    pub(crate) fn sync_card_scope(&mut self) {
        if !(victory_tracy::ON || crate::cardzones::times()) {
            return;
        }
        let scope = crate::cardzones::current_scope();
        if self.last_scope != Some(scope) {
            self.last_scope = Some(scope);
            self.cmds.push(Cmd::CardScope(scope));
        }
    }

    pub(crate) fn push_u32s(&mut self, items: &[u32]) -> (u32, u32) {
        let start = self.u32s.len() as u32;
        self.u32s.extend_from_slice(items);
        (start, items.len() as u32)
    }

    pub(crate) fn push_u64s(&mut self, items: &[u64]) -> (u32, u32) {
        let start = self.u64s.len() as u32;
        self.u64s.extend_from_slice(items);
        (start, items.len() as u32)
    }

    pub(crate) fn push_viewports(&mut self, items: &[D3D12_VIEWPORT]) -> (u32, u32) {
        let start = self.viewports.len() as u32;
        self.viewports.extend_from_slice(items);
        (start, items.len() as u32)
    }

    pub(crate) fn push_rects(&mut self, items: &[RECT]) -> (u32, u32) {
        let start = self.rects.len() as u32;
        self.rects.extend_from_slice(items);
        (start, items.len() as u32)
    }

    pub(crate) fn push_vertex_views(&mut self, items: &[VertexView]) -> (u32, u32) {
        let start = self.vertex_views.len() as u32;
        self.vertex_views.extend_from_slice(items);
        (start, items.len() as u32)
    }

    pub(crate) fn push_barriers(&mut self, items: &[crate::list::Barrier]) -> (u32, u32) {
        let start = self.barriers.len() as u32;
        self.barriers.extend_from_slice(items);
        (start, items.len() as u32)
    }
}

struct RecorderInner {
    pending: VecDeque<Batch>,
    pool: Vec<Batch>,
    working: bool,
}

/// Per-`List` command batch queue drained serially by the off-thread recording pool.
pub(crate) struct Recorder {
    list_ptr: AtomicUsize,
    execute: fn(usize, &Batch),
    inner: Mutex<RecorderInner>,
    enqueued: AtomicBool,
    done: Condvar,
    pool: &'static WorkerPool,
}

// SAFETY: `list_ptr` points to a heap-allocated `List` whose synchronization is
// governed by `RecorderInner::working` and `flush_and_wait` before destruction/access.
unsafe impl Send for Recorder {}
// SAFETY: same as `Send`.
unsafe impl Sync for Recorder {}

struct PoolQueue {
    queue: Mutex<VecDeque<Arc<Recorder>>>,
    wake: Condvar,
}

struct WorkerPool {
    shared: Arc<PoolQueue>,
}

static GLOBAL_POOL: OnceLock<WorkerPool> = OnceLock::new();

fn global_pool() -> &'static WorkerPool {
    GLOBAL_POOL.get_or_init(|| WorkerPool::start(crate::perf_flags::offthread_workers()))
}

impl WorkerPool {
    fn start(workers: usize) -> Self {
        let shared = Arc::new(PoolQueue {
            queue: Mutex::new(VecDeque::new()),
            wake: Condvar::new(),
        });
        let n = workers.max(1);
        for i in 0..n {
            let shared = Arc::clone(&shared);
            let _ = std::thread::Builder::new()
                .name(format!("victory-record-{i}"))
                .spawn(move || {
                    crate::host::record_thread();
                    #[cfg(windows)]
                    unsafe {
                        use windows_sys::Win32::System::Threading::{
                            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
                        };
                        // SAFETY: valid pseudo-handle for current worker thread.
                        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
                    }
                    worker_loop(&shared);
                });
        }
        Self { shared }
    }

    fn push(&self, rec: Arc<Recorder>) {
        let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.push_back(rec);
        drop(q);
        self.shared.wake.notify_one();
    }
}

struct WorkingGuard<'a>(&'a Arc<Recorder>);

impl Drop for WorkingGuard<'_> {
    fn drop(&mut self) {
        let wake = {
            let mut inner = self.0.inner.lock().unwrap_or_else(|e| e.into_inner());
            let had_working = inner.working;
            inner.working = false;
            self.0.done.notify_all();
            had_working && !inner.pending.is_empty() && !self.0.enqueued.swap(true, Ordering::AcqRel)
        };
        if wake {
            self.0.pool.push(Arc::clone(self.0));
        }
    }
}

fn worker_loop(shared: &PoolQueue) {
    loop {
        let rec = {
            let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(rec) = q.pop_front() {
                    break rec;
                }
                q = shared.wake.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        rec.drain_as_worker();
    }
}

impl Recorder {
    pub(crate) fn new(execute: fn(usize, &Batch)) -> Arc<Self> {
        Self::with_pool(execute, global_pool())
    }

    fn with_pool(execute: fn(usize, &Batch), pool: &'static WorkerPool) -> Arc<Self> {
        Arc::new(Self {
            list_ptr: AtomicUsize::new(0),
            execute,
            inner: Mutex::new(RecorderInner {
                pending: VecDeque::with_capacity(4),
                pool: Vec::with_capacity(4),
                working: false,
            }),
            enqueued: AtomicBool::new(false),
            done: Condvar::new(),
            pool,
        })
    }

    pub(crate) fn set_list(&self, list_ptr: usize) {
        self.list_ptr.store(list_ptr, Ordering::Release);
    }

    pub(crate) fn clear_list(&self) {
        self.list_ptr.store(0, Ordering::Release);
    }

    /// Enqueues a filled `Batch` and returns a recycled empty `Batch` for the caller.
    pub(crate) fn enqueue(self: &Arc<Self>, batch: Batch) -> Batch {
        if batch.is_empty() {
            return batch;
        }
        let (spare, wake) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.pending.push_back(batch);
            let spare = inner.pool.pop().unwrap_or_default();
            let wake = !inner.working && !self.enqueued.swap(true, Ordering::AcqRel);
            (spare, wake)
        };
        if wake {
            self.pool.push(Arc::clone(self));
        }
        spare
    }

    /// Drains all pending batches onto the underlying list on a worker thread.
    fn drain_as_worker(self: &Arc<Self>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.enqueued.store(false, Ordering::Release);
        if inner.working || inner.pending.is_empty() {
            return;
        }
        inner.working = true;
        drop(inner);
        self.drain_batches_locked();
    }

    fn drain_batches_locked(self: &Arc<Self>) {
        let _guard = WorkingGuard(self);
        loop {
            let batch = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                match inner.pending.pop_front() {
                    Some(b) => b,
                    None => {
                        inner.working = false;
                        self.done.notify_all();
                        break;
                    }
                }
            };
            let list_ptr = self.list_ptr.load(Ordering::Acquire);
            if list_ptr != 0 {
                (self.execute)(list_ptr, &batch);
            }
            let mut batch = batch;
            batch.clear();
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.pool.len() < BATCH_POOL_CAP {
                inner.pool.push(batch);
            }
        }
        // Reset worker thread's cardzones scope at batch drain end.
        if victory_tracy::ON || crate::cardzones::times() {
            let _ = crate::cardzones::title_records(None);
        }
    }

    /// Flushes `cur_batch` if non-empty and blocks until all pending work completes.
    /// If no worker has claimed the queue yet while batches are waiting, drains
    /// inline on the caller to avoid waiting behind saturated worker threads.
    pub(crate) fn flush_and_wait(self: &Arc<Self>, cur_batch: &mut Batch) {
        let local = if cur_batch.is_empty() {
            None
        } else {
            Some(std::mem::take(cur_batch))
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(b) = local {
            inner.pending.push_back(b);
        }
        if !inner.working && !inner.pending.is_empty() {
            inner.working = true;
            drop(inner);
            self.drain_batches_locked();
            inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        }
        while inner.working || !inner.pending.is_empty() {
            inner = self.done.wait(inner).unwrap_or_else(|e| e.into_inner());
        }
        if cur_batch.cmds.capacity() == 0
            && let Some(spare) = inner.pool.pop()
        {
            *cur_batch = spare;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    #[test]
    fn batches_execute_strictly_in_fifo_order_with_single_active_worker() {
        static TEST_POOL: OnceLock<WorkerPool> = OnceLock::new();
        let pool = TEST_POOL.get_or_init(|| WorkerPool::start(3));

        struct State {
            active: AtomicBool,
            overlap: AtomicBool,
            seq: Mutex<Vec<u32>>,
        }

        fn exec(ptr: usize, batch: &Batch) {
            // SAFETY: `ptr` points to live `State` for the duration of the test before `clear_list`.
            let state = unsafe { &*(ptr as *const State) };
            if state.active.swap(true, Ordering::SeqCst) {
                state.overlap.store(true, Ordering::SeqCst);
            }
            let mut seq = state.seq.lock().unwrap();
            for cmd in &batch.cmds {
                if let Cmd::StencilRef { reference } = *cmd {
                    seq.push(reference);
                }
            }
            drop(seq);
            state.active.store(false, Ordering::SeqCst);
        }

        let state = Box::new(State {
            active: AtomicBool::new(false),
            overlap: AtomicBool::new(false),
            seq: Mutex::new(Vec::new()),
        });
        let rec = Recorder::with_pool(exec, pool);
        rec.set_list((&*state as *const State) as usize);

        let mut cur = Batch::default();
        let total = 300u32;
        for i in 0..total {
            cur.cmds.push(Cmd::StencilRef { reference: i });
            if cur.cmds.len() >= BATCH_FLUSH_CMDS {
                cur = rec.enqueue(cur);
            }
        }
        rec.flush_and_wait(&mut cur);
        rec.clear_list();

        assert!(!state.overlap.load(Ordering::SeqCst), "two workers ran the same list concurrently");
        let got = state.seq.lock().unwrap();
        let expected: Vec<u32> = (0..total).collect();
        assert_eq!(*got, expected);
    }

    #[test]
    fn multiple_lists_run_across_pool_without_blocking_each_other() {
        static TEST_POOL: OnceLock<WorkerPool> = OnceLock::new();
        let pool = TEST_POOL.get_or_init(|| WorkerPool::start(2));

        struct Counter(AtomicU32);
        fn exec(ptr: usize, batch: &Batch) {
            // SAFETY: `ptr` points to live `Counter`.
            let c = unsafe { &*(ptr as *const Counter) };
            for cmd in &batch.cmds {
                if let Cmd::QuadMask { mask } = *cmd {
                    c.0.fetch_add(mask as u32, Ordering::Relaxed);
                }
            }
        }

        let c1 = Box::new(Counter(AtomicU32::new(0)));
        let c2 = Box::new(Counter(AtomicU32::new(0)));
        let r1 = Recorder::with_pool(exec, pool);
        let r2 = Recorder::with_pool(exec, pool);
        r1.set_list((&*c1 as *const Counter) as usize);
        r2.set_list((&*c2 as *const Counter) as usize);

        let mut b1 = Batch::default();
        let mut b2 = Batch::default();
        for _ in 0..100 {
            b1.cmds.push(Cmd::QuadMask { mask: 2 });
            b2.cmds.push(Cmd::QuadMask { mask: 3 });
        }
        b1 = r1.enqueue(b1);
        b2 = r2.enqueue(b2);
        r1.flush_and_wait(&mut b1);
        r2.flush_and_wait(&mut b2);
        r1.clear_list();
        r2.clear_list();

        assert_eq!(c1.0.load(Ordering::Relaxed), 200);
        assert_eq!(c2.0.load(Ordering::Relaxed), 300);
    }

    #[test]
    fn enqueue_concurrent_with_worker_drain_never_strands_batch() {
        static TEST_POOL: OnceLock<WorkerPool> = OnceLock::new();
        let pool = TEST_POOL.get_or_init(|| WorkerPool::start(2));

        struct ClosedCount(AtomicU32);
        fn exec(ptr: usize, batch: &Batch) {
            // SAFETY: `ptr` points to live `ClosedCount`.
            let c = unsafe { &*(ptr as *const ClosedCount) };
            for cmd in &batch.cmds {
                if matches!(cmd, Cmd::Close) {
                    c.0.fetch_add(1, Ordering::Release);
                }
            }
        }

        let closed = Box::new(ClosedCount(AtomicU32::new(0)));
        let rec = Recorder::with_pool(exec, pool);
        rec.set_list((&*closed as *const ClosedCount) as usize);

        let rounds = 400u32;
        for _ in 0..rounds {
            let mut b = Batch::default();
            b.cmds.push(Cmd::Close);
            let _ = rec.enqueue(b);
            std::thread::yield_now();
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while closed.0.load(Ordering::Acquire) < rounds {
            assert!(
                std::time::Instant::now() < deadline,
                "stranded batch: executed {} of {rounds} without flush_and_wait",
                closed.0.load(Ordering::Acquire),
            );
            std::thread::yield_now();
        }
        rec.clear_list();
    }
}
