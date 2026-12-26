//! Vendor-agnostic title-frame GPU timestamp pacer (`VICTORY_GPU_PACER`,
//! default `auto`).
//!
//! Brings Anti-Lag-2-style GPU-timed input pacing to AMD Radeon, Intel Arc,
//! and NVIDIA GPUs whenever NVIDIA Reflex and Intel XeLL are inactive:
//! - Wraps graphics-queue `ExecuteCommandLists` batches with lightweight
//!   pre-recorded `D3D12_QUERY_HEAP_TYPE_TIMESTAMP` begin/end +
//!   `ResolveQueryData` command lists (zero per-frame command-list recording,
//!   zero extra `ExecuteCommandLists` calls).
//! - Calibrates GPU timestamps against host QPC via
//!   `ID3D12CommandQueue::GetClockCalibration` with 25% EMA drift tracking
//!   every 500 ms.
//! - Runs the Anti-Lag 2 control law (`Controller`) on completed title frames'
//!   merged GPU busy span and minimum submission queuing delay, sleeping before
//!   each game tick (`reflex::tick_begin`) using the high-resolution waitable
//!   timer while honoring any configured FPS cap.
//! - Strictly mutually exclusive with active NVIDIA Reflex and Intel XeLL.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use smallvec::SmallVec;
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

const ONE_MS_NS: u64 = 1_000_000;
const MAX_FRAME_TIME_NS: u64 = 200 * ONE_MS_NS;
const MAX_SLEEP_NS: u64 = 100 * ONE_MS_NS;
const RECALIBRATE_INTERVAL_NS: u64 = 500 * ONE_MS_NS;

const MAX_FRAMES: usize = 4;
const MAX_SUBMISSIONS_PER_FRAME: usize = 256;
const MAX_SUBMISSIONS: usize = MAX_FRAMES * MAX_SUBMISSIONS_PER_FRAME;
const MAX_QUERIES: usize = MAX_SUBMISSIONS * 2;

/// User configuration for `VICTORY_GPU_PACER`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Off,
    Auto,
    On,
}

pub(crate) fn parse_mode(val: Option<&str>) -> Mode {
    match val.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("0" | "off" | "false" | "no") => Mode::Off,
        Some("1" | "on" | "true" | "yes") => Mode::On,
        Some("auto" | "") | None => Mode::Auto,
        Some(other) => {
            tracing::warn!(value = other, "VICTORY_GPU_PACER: unrecognized value, using auto");
            Mode::Auto
        }
    }
}

fn configured_mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let m = parse_mode(std::env::var("VICTORY_GPU_PACER").ok().as_deref());
        if m == Mode::Off {
            tracing::info!("GPU pacer: disabled by VICTORY_GPU_PACER=0");
        }
        m
    })
}

/// Fast-path atomic checked by `Host::send_lists`/`send_groups` on every graphics submit.
static RECORDING: AtomicBool = AtomicBool::new(false);

pub(crate) fn is_active() -> bool {
    RECORDING.load(Ordering::Relaxed)
}

#[cfg(windows)]
fn qpc_freq() -> u64 {
    static FREQ: OnceLock<u64> = OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: valid out-pointer for `QueryPerformanceFrequency`.
        unsafe {
            windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut f);
        }
        u64::try_from(f).ok().filter(|&v| v > 0).unwrap_or(10_000_000)
    })
}

#[cfg(windows)]
fn qpc_to_ns(qpc: u64, freq: u64) -> u64 {
    ((u128::from(qpc) * 1_000_000_000u128) / u128::from(freq.max(1))) as u64
}

#[cfg(windows)]
fn monotonic_ns() -> u64 {
    let mut counter = 0i64;
    // SAFETY: valid out-pointer for `QueryPerformanceCounter`.
    unsafe {
        windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut counter);
    }
    qpc_to_ns(counter.max(0) as u64, qpc_freq())
}

#[cfg(not(windows))]
fn monotonic_ns() -> u64 {
    0
}

/// Maps GPU device timestamps to monotonic host nanoseconds with 25% EMA drift tracking.
#[derive(Clone, Copy, Debug)]
struct Calibration {
    base_device_ts: u64,
    base_host_ns: u64,
    timestamp_period_ns: f64,
}

impl Calibration {
    fn new(device_ts: u64, host_ns: u64, timestamp_period_ns: f64) -> Self {
        Self {
            base_device_ts: device_ts,
            base_host_ns: host_ns,
            timestamp_period_ns,
        }
    }

    fn predicted_ticks(&self, host_ns: u64) -> u64 {
        let elapsed = host_ns.saturating_sub(self.base_host_ns);
        let ticks = (elapsed as f64 / self.timestamp_period_ns).round() as u64;
        self.base_device_ts.wrapping_add(ticks)
    }

    /// Update calibration anchor with 25% EMA error correction; snaps cleanly after pauses/wraps.
    fn update(&mut self, device_ts: u64, host_ns: u64) {
        let predicted = self.predicted_ticks(host_ns);
        let error = device_ts.wrapping_sub(predicted) as i64;
        let stopped = error.unsigned_abs() as f64 * self.timestamp_period_ns > MAX_FRAME_TIME_NS as f64;
        self.base_host_ns = host_ns;
        self.base_device_ts = if stopped {
            device_ts
        } else {
            predicted.wrapping_add_signed(error / 4)
        };
    }

    fn device_to_host_ns(&self, device_ts: u64) -> i64 {
        let delta_ticks = device_ts.wrapping_sub(self.base_device_ts) as i64;
        let delta_ns = (delta_ticks as f64 * self.timestamp_period_ns) as i128;
        (self.base_host_ns as i128)
            .saturating_add(delta_ns)
            .clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }
}

/// Pure Anti-Lag 2 control law isolated for deterministic testing.
#[derive(Clone, Copy, Debug, Default)]
struct Controller {
    avg_frame_time: u64,
    deviation: u64,
    prev_input_begin: u64,
    queuing_delay: i64,
    recalibrate_when: u64,
}

impl Controller {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn on_frame(&mut self, frame_time: u64, min_delay: u64) {
        if frame_time > 0 {
            // Clamp isolated upward hitch spikes relative to established baseline so
            // one shader-compile/streaming hitch cannot poison `avg_frame_time` and
            // `queuing_delay` into multi-frame 40-100 ms stalls.
            let cap = if self.avg_frame_time > 0 {
                self.avg_frame_time.saturating_mul(2).max(33 * ONE_MS_NS)
            } else {
                u64::MAX
            };
            let capped_ft = frame_time.min(cap);
            let capped_delay = min_delay.min(cap);
            let expected_total = self.queuing_delay + self.avg_frame_time as i64;
            let current_total = capped_delay as i64 + capped_ft as i64;
            let deviation = (expected_total - current_total).unsigned_abs();
            let diff = deviation as i64 - self.deviation as i64;
            self.deviation = (self.deviation as i64 + diff / 8).max(0) as u64;
            // Asymmetric EMA: recover quickly downward (1/2), ramp conservatively upward (1/4).
            self.avg_frame_time = if self.avg_frame_time == 0 {
                capped_ft
            } else if capped_ft < self.avg_frame_time {
                (self.avg_frame_time + capped_ft) / 2
            } else {
                self.avg_frame_time + (capped_ft - self.avg_frame_time) / 4
            };
            self.queuing_delay = -self.queuing_delay / 4 + (capped_delay as i64) / 2;
        } else {
            self.queuing_delay = -self.queuing_delay / 4 + (min_delay as i64) / 2;
        }
    }

    fn wait_time(&self, interval_ns: u64) -> u64 {
        let slack = self.deviation.min(ONE_MS_NS) as i64;
        let delay = (self.avg_frame_time as i64 + self.queuing_delay - slack).max(0) as u64;
        delay.max(interval_ns)
    }

    fn next_deadline(&mut self, now: u64, interval_ns: u64) -> (u64, bool) {
        let delay = self.wait_time(interval_ns);
        let next_deadline = if self.prev_input_begin == 0 {
            now
        } else {
            self.prev_input_begin
                .saturating_add(delay)
                .min(now.saturating_add(MAX_SLEEP_NS))
        };
        let should_recalibrate = next_deadline > self.recalibrate_when;
        if should_recalibrate {
            self.recalibrate_when = next_deadline.saturating_add(RECALIBRATE_INTERVAL_NS);
        }
        self.prev_input_begin = now.max(next_deadline);
        (next_deadline, should_recalibrate)
    }
}

#[derive(Clone, Copy, Debug)]
struct QuerySlot {
    slot: usize,
    submit_ts: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct FrameRecord {
    bank: usize,
    signal_value: u64,
    pairs: usize,
    incomplete: bool,
}

struct PacerState {
    enabled: bool,
    frames: VecDeque<FrameRecord>,
    active_frame: Option<FrameRecord>,
    queries: VecDeque<QuerySlot>,
    bank_in_use: [bool; MAX_FRAMES],
    bank_fence: [u64; MAX_FRAMES],
    next_bank: usize,
    frame_gen: u64,
    fence_value: u64,
    calibration: Calibration,
}

#[derive(Default)]
struct TelemetryWindow {
    started_ns: u64,
    inputs: u64,
    evaluated: u64,
    sleep_ns_sum: u64,
    max_queuing_ns: u64,
}

struct ResolveBank {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    as_cl: ID3D12CommandList,
}

struct GpuPacer {
    queue: ID3D12CommandQueue,
    _allocator: ID3D12CommandAllocator,
    _query_heap: ID3D12QueryHeap,
    _readback: ID3D12Resource,
    readback_ptr: *const u64,
    begin_lists: Box<[ID3D12CommandList]>,
    end_lists: Box<[ID3D12CommandList]>,
    /// Serializes `end_frame` and owns each bank's resettable resolve list so
    /// every frame resolves strictly the exact `finished.pairs * 2` written queries.
    resolve_banks: Mutex<[ResolveBank; MAX_FRAMES]>,
    fence: ID3D12Fence,
    timestamp_period_ns: f64,
    has_active_frame: AtomicBool,
    state: Mutex<PacerState>,
    controller: Mutex<Controller>,
    stats: Mutex<TelemetryWindow>,
}

// SAFETY: D3D12 COM objects and readback mapping live for the process lifetime;
// every access to `readback_ptr` reads only slots whose GPU fence has completed
// while `slot_in_use` prevents reuse under `self.state`.
unsafe impl Send for GpuPacer {}
// SAFETY: all mutable state is guarded by internal mutexes.
unsafe impl Sync for GpuPacer {}

impl GpuPacer {
    fn create(device: &ID3D12Device, queue: &ID3D12CommandQueue) -> Option<Self> {
        // SAFETY: live graphics queue.
        let freq = unsafe { queue.GetTimestampFrequency() }.ok().filter(|&f| f > 0)?;
        let timestamp_period_ns = 1_000_000_000.0 / (freq as f64);
        let (dev_ts, host_ns) = read_calibrated_pair(queue)?;

        // SAFETY: plain D3D12 query heap, readback buffer, allocator, and fence creation.
        unsafe {
            let mut query_heap: Option<ID3D12QueryHeap> = None;
            device
                .CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC {
                        Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                        Count: MAX_QUERIES as u32,
                        NodeMask: 0,
                    },
                    &mut query_heap,
                )
                .ok()?;
            let query_heap = query_heap?;

            let buf_bytes = (MAX_QUERIES * size_of::<u64>()) as u64;
            let heap_props = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_READBACK,
                ..Default::default()
            };
            let buf_desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: buf_bytes,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let mut readback: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &heap_props,
                    D3D12_HEAP_FLAG_NONE,
                    &buf_desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut readback,
                )
                .ok()?;
            let readback = readback?;
            let mut mapped: *mut std::ffi::c_void = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut mapped)).ok()?;
            if mapped.is_null() {
                return None;
            }
            let readback_ptr = mapped.cast::<u64>();

            let allocator: ID3D12CommandAllocator =
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).ok()?;
            let mut begin_vec: Vec<ID3D12CommandList> = Vec::with_capacity(MAX_SUBMISSIONS);
            let mut end_vec: Vec<ID3D12CommandList> = Vec::with_capacity(MAX_SUBMISSIONS);
            for slot in 0..MAX_SUBMISSIONS {
                let q0 = (slot * 2) as u32;
                let q1 = q0 + 1;
                let begin: ID3D12GraphicsCommandList = device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                    .ok()?;
                begin.EndQuery(&query_heap, D3D12_QUERY_TYPE_TIMESTAMP, q0);
                begin.Close().ok()?;
                begin_vec.push(begin.cast().ok()?);

                // Omit mid-frame `ResolveQueryData` here: resolving once per
                // frame in `end_frame` eliminates 20-32 GPU pipe drains per frame.
                let end: ID3D12GraphicsCommandList = device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                    .ok()?;
                end.EndQuery(&query_heap, D3D12_QUERY_TYPE_TIMESTAMP, q1);
                end.Close().ok()?;
                end_vec.push(end.cast().ok()?);
            }
            let mut resolve_vec: Vec<ResolveBank> = Vec::with_capacity(MAX_FRAMES);
            for _bank in 0..MAX_FRAMES {
                let bank_alloc: ID3D12CommandAllocator =
                    device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).ok()?;
                let list: ID3D12GraphicsCommandList = device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &bank_alloc, None)
                    .ok()?;
                list.Close().ok()?;
                let as_cl: ID3D12CommandList = list.cast().ok()?;
                resolve_vec.push(ResolveBank { allocator: bank_alloc, list, as_cl });
            }
            let begin_lists = begin_vec.into_boxed_slice();
            let end_lists = end_vec.into_boxed_slice();
            let resolve_banks: [ResolveBank; MAX_FRAMES] = resolve_vec.try_into().ok()?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;

            Some(Self {
                queue: queue.clone(),
                _allocator: allocator,
                _query_heap: query_heap,
                _readback: readback,
                readback_ptr,
                begin_lists,
                end_lists,
                resolve_banks: Mutex::new(resolve_banks),
                fence,
                timestamp_period_ns,
                has_active_frame: AtomicBool::new(false),
                state: Mutex::new(PacerState {
                    enabled: false,
                    frames: VecDeque::with_capacity(MAX_FRAMES),
                    active_frame: None,
                    queries: VecDeque::with_capacity(MAX_SUBMISSIONS),
                    bank_in_use: [false; MAX_FRAMES],
                    bank_fence: [0; MAX_FRAMES],
                    next_bank: 0,
                    frame_gen: 0,
                    fence_value: 0,
                    calibration: Calibration::new(dev_ts, host_ns, timestamp_period_ns),
                }),
                controller: Mutex::new(Controller::default()),
                stats: Mutex::new(TelemetryWindow::default()),
            })
        }
    }

    fn disable_state(&self, st: &mut PacerState) {
        RECORDING.store(false, Ordering::Release);
        self.has_active_frame.store(false, Ordering::Release);
        st.enabled = false;
        st.frame_gen = st.frame_gen.wrapping_add(1);
        st.active_frame = None;
        st.frames.clear();
        st.queries.clear();
        st.bank_in_use = [false; MAX_FRAMES];
    }

    fn enable(&self) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let st = &mut *guard;
        if st.enabled {
            return true;
        }
        let Some((dev_ts, host_ns)) = read_calibrated_pair(&self.queue) else {
            return false;
        };
        st.calibration = Calibration::new(dev_ts, host_ns, self.timestamp_period_ns);
        st.frame_gen = st.frame_gen.wrapping_add(1);
        st.frames.clear();
        st.queries.clear();
        st.bank_in_use = [false; MAX_FRAMES];
        st.active_frame = None;
        st.enabled = true;
        self.has_active_frame.store(false, Ordering::Release);
        RECORDING.store(true, Ordering::Release);
        tracing::info!(
            period_ns = format_args!("{:.3}", self.timestamp_period_ns),
            "GPU pacer: pacing title frames from D3D12 graphics timestamps (VICTORY_GPU_PACER)"
        );
        true
    }

    fn disable(&self) {
        let mut ctrl = self.controller.lock().unwrap_or_else(|e| e.into_inner());
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.enabled && !RECORDING.load(Ordering::Relaxed) {
            return;
        }
        self.disable_state(&mut st);
        ctrl.reset();
        *self.stats.lock().unwrap_or_else(|e| e.into_inner()) = TelemetryWindow::default();
    }

    fn claim_bank(st: &mut PacerState, completed: u64) -> Option<usize> {
        for offset in 0..MAX_FRAMES {
            let bank = (st.next_bank + offset) % MAX_FRAMES;
            if !st.bank_in_use[bank] && st.bank_fence[bank] <= completed {
                st.bank_in_use[bank] = true;
                st.next_bank = (bank + 1) % MAX_FRAMES;
                return Some(bank);
            }
        }
        None
    }

    fn end_frame(&self) {
        // Hold `resolve_banks` across `end_frame` so concurrent presents cannot
        // reorder `st.frames` relative to `st.queries` or race on a bank's allocator.
        let banks = self.resolve_banks.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: plain fence query on live fence.
        let completed = unsafe { self.fence.GetCompletedValue() };
        if completed == u64::MAX {
            drop(banks);
            self.disable();
            return;
        }
        let to_resolve = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.enabled {
                return;
            }
            st.frame_gen = st.frame_gen.wrapping_add(1);
            let finished = st.active_frame.take();
            let resolve = if let Some(mut finished) = finished {
                if finished.pairs > 0 && !finished.incomplete {
                    let signal_value = st.fence_value + 1;
                    st.fence_value = signal_value;
                    finished.signal_value = signal_value;
                    st.bank_fence[finished.bank] = signal_value;
                    Some(finished)
                } else {
                    let drain_n = finished.pairs.min(st.queries.len());
                    for _ in 0..drain_n {
                        st.queries.pop_back();
                    }
                    st.bank_in_use[finished.bank] = false;
                    None
                }
            } else {
                None
            };
            if st.frames.len() < MAX_FRAMES
                && let Some(bank) = Self::claim_bank(&mut st, completed)
            {
                st.active_frame = Some(FrameRecord { bank, ..FrameRecord::default() });
                self.has_active_frame.store(true, Ordering::Release);
            } else {
                self.has_active_frame.store(false, Ordering::Release);
            }
            resolve
        };

        let Some(finished) = to_resolve else {
            return;
        };
        let bank = &banks[finished.bank];
        let first_q = (finished.bank * MAX_SUBMISSIONS_PER_FRAME * 2) as u32;
        let query_count = (finished.pairs * 2) as u32;
        // SAFETY: `finished.bank`'s prior fence completed before this bank was
        // claimed, so its allocator is idle; `query_count` covers strictly the
        // `finished.pairs * 2` written timestamp slots for this frame.
        let recorded = unsafe {
            bank.allocator.Reset().is_ok()
                && bank.list.Reset(&bank.allocator, None).is_ok()
                && {
                    bank.list.ResolveQueryData(
                        &self._query_heap,
                        D3D12_QUERY_TYPE_TIMESTAMP,
                        first_q,
                        query_count,
                        &self._readback,
                        u64::from(first_q) * 8,
                    );
                    bank.list.Close().is_ok()
                }
        };
        let signalled = recorded && {
            let lists = [Some(bank.as_cl.clone())];
            // SAFETY: `bank.as_cl` is freshly closed above; executes once per frame.
            unsafe {
                crate::residency::execute(&self.queue, &lists);
                self.queue.Signal(&self.fence, finished.signal_value).is_ok()
            }
        };
        if signalled {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.enabled {
                st.frames.push_back(finished);
            } else {
                st.bank_in_use[finished.bank] = false;
            }
        } else {
            {
                let mut ctrl = self.controller.lock().unwrap_or_else(|e| e.into_inner());
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.bank_fence[finished.bank] = u64::MAX;
                self.disable_state(&mut st);
                ctrl.reset();
                *self.stats.lock().unwrap_or_else(|e| e.into_inner()) = TelemetryWindow::default();
            }
            tracing::warn!(
                bank = finished.bank,
                signal_value = finished.signal_value,
                "GPU pacer: queue.Signal failed after end-of-frame resolve; disabling pacer"
            );
        }
    }

    /// Wraps one graphics-queue submission with begin/end timestamp lists.
    ///
    /// # Safety
    /// Same as `crate::residency::execute`.
    unsafe fn execute_wrapped(&self, queue: &ID3D12CommandQueue, lists: &[Option<ID3D12CommandList>]) {
        const _: () = assert!(
            size_of::<Option<ID3D12CommandList>>() == size_of::<*mut std::ffi::c_void>()
                && align_of::<Option<ID3D12CommandList>>() == align_of::<*mut std::ffi::c_void>()
        );
        if lists.is_empty() || !self.has_active_frame.load(Ordering::Acquire) {
            if !lists.is_empty() {
                // SAFETY: forwarded from caller.
                unsafe { crate::residency::execute(queue, lists) };
            }
            return;
        }
        // Sample host timestamp before `ExecuteCommandLists` so queuing delay
        // reflects true CPU->GPU submit latency, and reserve `slot` + enqueue
        // `QuerySlot` under one lock so `frame.pairs` and `st.queries` stay 1:1.
        let submit_ts = monotonic_ns();
        let reserved = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.enabled {
                None
            } else if let Some(mut frame) = st.active_frame {
                if frame.incomplete || frame.pairs >= MAX_SUBMISSIONS_PER_FRAME {
                    frame.incomplete = true;
                    st.active_frame = Some(frame);
                    self.has_active_frame.store(false, Ordering::Release);
                    None
                } else {
                    let slot = frame.bank * MAX_SUBMISSIONS_PER_FRAME + frame.pairs;
                    frame.pairs += 1;
                    st.active_frame = Some(frame);
                    st.queries.push_back(QuerySlot { slot, submit_ts });
                    Some((
                        self.begin_lists[slot].as_raw(),
                        self.end_lists[slot].as_raw(),
                    ))
                }
            } else {
                None
            }
        };
        let Some((begin_raw, end_raw)) = reserved else {
            // SAFETY: forwarded from caller.
            unsafe { crate::residency::execute(queue, lists) };
            return;
        };

        // Pass borrowed raw COM pointers without per-submit AddRef/Release churn.
        let mut wrapped: SmallVec<[*mut std::ffi::c_void; 32]> = SmallVec::with_capacity(lists.len() + 2);
        wrapped.push(begin_raw);
        for l in lists {
            wrapped.push(l.as_ref().map_or(std::ptr::null_mut(), Interface::as_raw));
        }
        wrapped.push(end_raw);

        // SAFETY: `self.begin_lists`/`end_lists` live for the process lifetime,
        // `lists` remain borrowed and alive through synchronous `execute`, and
        // `Option<ID3D12CommandList>` has the exact ABI layout of `*mut c_void`
        // (asserted above); borrowing as `&[Option<ID3D12CommandList>]` never drops.
        unsafe {
            let slice = std::slice::from_raw_parts(
                wrapped.as_ptr().cast::<Option<ID3D12CommandList>>(),
                wrapped.len(),
            );
            crate::residency::execute(queue, slice);
        }
    }

    fn evaluate(&self, ctrl: &mut Controller) -> bool {
        loop {
            let (frame, calibration, slots, pairs) = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let st = &mut *guard;
                if !st.enabled {
                    return false;
                }
                let Some(&frame) = st.frames.front() else {
                    return true;
                };
                // SAFETY: plain query on live fence.
                let completed = unsafe { self.fence.GetCompletedValue() };
                if completed == u64::MAX {
                    return false;
                }
                if completed < frame.signal_value {
                    return true;
                }
                st.frames.pop_front();
                let drain_n = frame.pairs.min(st.queries.len());
                let cap = if frame.incomplete { 0 } else { drain_n };
                let mut slots: SmallVec<[QuerySlot; 64]> = SmallVec::with_capacity(cap);
                let mut pairs: SmallVec<[(u64, u64); 64]> = SmallVec::with_capacity(cap);
                for q in st.queries.drain(..drain_n) {
                    if !frame.incomplete {
                        let q0 = q.slot * 2;
                        // SAFETY: `fence.GetCompletedValue() >= frame.signal_value` guarantees GPU
                        // `ResolveQueryData` for `frame.bank` has finished writing into the
                        // persistently-mapped readback buffer, and `bank_in_use[frame.bank]` remains
                        // `true` under `self.state` until after these reads complete.
                        let (t0, t1) = unsafe {
                            (
                                std::ptr::read_volatile(self.readback_ptr.add(q0)),
                                std::ptr::read_volatile(self.readback_ptr.add(q0 + 1)),
                            )
                        };
                        slots.push(q);
                        pairs.push((t0, t1));
                    }
                }
                st.bank_in_use[frame.bank] = false;
                (frame, st.calibration, slots, pairs)
            };

            if frame.incomplete {
                continue;
            }
            if let Some((duration, delay)) = compute_frame_metrics(&slots, &pairs, &calibration) {
                ctrl.on_frame(duration, delay);
                let mut stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
                stats.evaluated += 1;
                stats.max_queuing_ns = stats.max_queuing_ns.max(delay);
            }
        }
    }

    fn tick_and_sleep(&self, interval_ns: u64) {
        let (next_deadline, recal, snap) = {
            let mut ctrl = self.controller.lock().unwrap_or_else(|e| e.into_inner());
            if !self.evaluate(&mut ctrl) {
                drop(ctrl);
                self.disable();
                return;
            }
            let now = monotonic_ns();
            let (deadline, recal) = ctrl.next_deadline(now, interval_ns);
            (deadline, recal, *ctrl)
        };
        // Call `GetClockCalibration` outside `self.controller` lock to avoid
        // holding the controller mutex across a D3D12 UMD/kernel queue call.
        if recal && let Some((dev_ts, host_ns)) = read_calibrated_pair(&self.queue) {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.calibration.update(dev_ts, host_ns);
        }

        let before = monotonic_ns();
        let wait_ns = next_deadline.saturating_sub(before).min(MAX_SLEEP_NS);
        if wait_ns > 0 {
            crate::frame::sleep_for(Duration::from_nanos(wait_ns));
        }
        let after = monotonic_ns();
        let slept_ns = after.saturating_sub(before);

        let mut stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        if stats.started_ns == 0 {
            stats.started_ns = after;
        }
        stats.inputs += 1;
        stats.sleep_ns_sum = stats.sleep_ns_sum.saturating_add(slept_ns);
        if after.saturating_sub(stats.started_ns) >= 5_000_000_000 && stats.evaluated > 0 {
            let avg_sleep_ms = (stats.sleep_ns_sum as f64 / stats.inputs as f64) / 1e6;
            tracing::debug!(
                evaluated = stats.evaluated,
                avg_gpu_ms = format_args!("{:.2}", snap.avg_frame_time as f64 / 1e6),
                queuing_delay_ms = format_args!("{:.2}", snap.queuing_delay as f64 / 1e6),
                max_min_delay_ms = format_args!("{:.2}", stats.max_queuing_ns as f64 / 1e6),
                deviation_ms = format_args!("{:.2}", snap.deviation as f64 / 1e6),
                avg_sleep_ms = format_args!("{:.2}", avg_sleep_ms),
                "GPU pacer: 5s summary"
            );
            stats.started_ns = after;
            stats.inputs = 0;
            stats.evaluated = 0;
            stats.sleep_ns_sum = 0;
            stats.max_queuing_ns = 0;
        }
    }
}

fn read_calibrated_pair(queue: &ID3D12CommandQueue) -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        let mut gpu_ts = 0u64;
        let mut cpu_qpc = 0u64;
        // SAFETY: live graphics queue and valid out-pointers.
        unsafe { queue.GetClockCalibration(&mut gpu_ts, &mut cpu_qpc) }.ok()?;
        if cpu_qpc == 0 {
            return None;
        }
        Some((gpu_ts, qpc_to_ns(cpu_qpc, qpc_freq())))
    }
    #[cfg(not(windows))]
    {
        let _ = queue;
        None
    }
}

fn compute_frame_metrics(
    slots: &[QuerySlot],
    pairs: &[(u64, u64)],
    calibration: &Calibration,
) -> Option<(u64, u64)> {
    let mut intervals: SmallVec<[(u64, u64); 32]> = SmallVec::with_capacity(slots.len());
    let mut min_delay = i64::MAX;

    for (slot, &(begin_gpu, end_gpu)) in slots.iter().zip(pairs.iter()) {
        if end_gpu > begin_gpu {
            intervals.push((begin_gpu, end_gpu));
            let begin_host_ns = calibration.device_to_host_ns(begin_gpu);
            let submission_delay = begin_host_ns.saturating_sub(slot.submit_ts as i64);
            min_delay = min_delay.min(submission_delay);
        }
    }

    if intervals.is_empty() {
        return None;
    }

    intervals.sort_unstable_by_key(|&(start, _)| start);
    let mut busy_ticks = 0u64;
    let (mut cur_start, mut cur_end) = intervals[0];
    for &(start, end) in &intervals[1..] {
        if start <= cur_end {
            cur_end = cur_end.max(end);
        } else {
            busy_ticks = busy_ticks.saturating_add(cur_end - cur_start);
            cur_start = start;
            cur_end = end;
        }
    }
    busy_ticks = busy_ticks.saturating_add(cur_end - cur_start);

    let frame_time = ((busy_ticks as f64) * calibration.timestamp_period_ns) as u64;
    Some((
        frame_time.min(MAX_FRAME_TIME_NS),
        (min_delay.max(0) as u64).min(MAX_FRAME_TIME_NS),
    ))
}

static PACER: OnceLock<Option<GpuPacer>> = OnceLock::new();

fn pacer() -> Option<&'static GpuPacer> {
    if configured_mode() == Mode::Off {
        return None;
    }
    PACER
        .get_or_init(|| {
            let host = crate::host::host()?;
            let created = GpuPacer::create(&host.device, host.graphics_queue());
            if created.is_none() {
                tracing::info!("GPU pacer: D3D12 clock calibration or timestamp queries unavailable");
            }
            created
        })
        .as_ref()
}

/// Disables the GPU timestamp pacer (called when NVIDIA Reflex or Intel XeLL takes over).
pub(crate) fn suspend() {
    if !RECORDING.load(Ordering::Relaxed) {
        return;
    }
    if let Some(Some(p)) = PACER.get() {
        p.disable();
    } else {
        RECORDING.store(false, Ordering::Release);
    }
}

const fn should_suspend(mode: Mode, xefg_reserves: bool, fg_running: bool) -> bool {
    match mode {
        Mode::Off => true,
        Mode::Auto => xefg_reserves || fg_running,
        Mode::On => xefg_reserves,
    }
}

/// Runs one tick of the vendor-agnostic GPU timestamp pacer when NVIDIA Reflex
/// and Intel XeLL are inactive (and, in `auto` mode, when frame generation is
/// inactive).
pub(crate) fn tick_sleep() {
    if should_suspend(
        configured_mode(),
        crate::xefg::reserves_latency(),
        crate::dlssfg::running().is_some(),
    ) {
        suspend();
        return;
    }
    let Some(p) = pacer() else { return };
    if !RECORDING.load(Ordering::Acquire) && !p.enable() {
        return;
    }
    p.tick_and_sleep(crate::frame::current_interval_ns());
}

/// Closes the active title frame's GPU timestamp record at `Present`.
pub(crate) fn end_frame() {
    if !RECORDING.load(Ordering::Relaxed) {
        return;
    }
    if let Some(Some(p)) = PACER.get() {
        p.end_frame();
    }
}

/// Executes a graphics-queue batch, wrapping it with timestamp queries when
/// the pacer is active; zero-overhead direct pass-through otherwise.
///
/// # Safety
/// Same as `crate::residency::execute`.
pub(crate) unsafe fn execute(queue: &ID3D12CommandQueue, lists: &[Option<ID3D12CommandList>]) {
    if !RECORDING.load(Ordering::Relaxed) {
        // SAFETY: forwarded from caller.
        unsafe { crate::residency::execute(queue, lists) };
        return;
    }
    if let Some(Some(p)) = PACER.get() {
        // SAFETY: forwarded from caller.
        unsafe { p.execute_wrapped(queue, lists) };
    } else {
        // SAFETY: forwarded from caller.
        unsafe { crate::residency::execute(queue, lists) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_parses_auto_on_off() {
        assert_eq!(parse_mode(None), Mode::Auto);
        assert_eq!(parse_mode(Some("")), Mode::Auto);
        assert_eq!(parse_mode(Some("auto")), Mode::Auto);
        assert_eq!(parse_mode(Some("1")), Mode::On);
        assert_eq!(parse_mode(Some("on")), Mode::On);
        assert_eq!(parse_mode(Some("0")), Mode::Off);
        assert_eq!(parse_mode(Some("off")), Mode::Off);
    }

    #[test]
    fn calibration_tracks_ema_drift_and_snaps_after_pause() {
        // 10 ns per GPU tick (100 MHz).
        let mut cal = Calibration::new(1_000, 1_000_000, 10.0);
        // 10 ms later, predicted ticks = 1_000 + 1_000_000 = 1_001_000; drift = +400 ticks -> EMA adds +100.
        cal.update(1_001_400, 11_000_000);
        assert_eq!(cal.base_device_ts, 1_001_100);
        assert_eq!(cal.device_to_host_ns(1_001_100), 11_000_000);
        assert_eq!(cal.device_to_host_ns(1_001_200), 11_001_000);

        // After a long GPU pause (>200 ms discrepancy), snap straight to observed tick.
        cal.update(5_000, 500_000_000);
        assert_eq!(cal.base_device_ts, 5_000);
    }

    #[test]
    fn compute_frame_metrics_merges_overlapping_intervals_and_min_delay() {
        let cal = Calibration::new(0, 0, 10.0);
        let slots = [
            QuerySlot { slot: 0, submit_ts: 1_000_000 },
            QuerySlot { slot: 1, submit_ts: 3_000_000 },
            QuerySlot { slot: 2, submit_ts: 5_000_000 },
        ];
        // Interval 0: [2ms, 5ms], Interval 1: [4ms, 7ms] (overlaps -> [2ms, 7ms] = 5ms),
        // Interval 2: [8ms, 10ms] (+2ms -> total 7ms).
        // Queuing delays: 1ms, 1ms, 3ms -> min = 1ms.
        let pairs = [
            (200_000, 500_000),
            (400_000, 700_000),
            (800_000, 1_000_000),
        ];
        let (busy, min_delay) = compute_frame_metrics(&slots, &pairs, &cal).unwrap();
        assert_eq!(busy, 7 * ONE_MS_NS);
        assert_eq!(min_delay, ONE_MS_NS);
    }

    #[test]
    fn controller_converges_and_honors_fps_cap_interval() {
        let mut ctrl = Controller::default();
        for _ in 0..8 {
            ctrl.on_frame(12 * ONE_MS_NS, 2 * ONE_MS_NS);
        }
        let uncapped = ctrl.wait_time(0);
        assert!(uncapped >= 11 * ONE_MS_NS && uncapped <= 14 * ONE_MS_NS, "got {uncapped}");
        // 60 FPS cap (16.667 ms) dominates when GPU frame time is 12 ms.
        assert_eq!(ctrl.wait_time(16_667_000), 16_667_000);

        let (d0, recal0) = ctrl.next_deadline(1_000_000_000, 0);
        assert_eq!(d0, 1_000_000_000);
        assert!(recal0);
        let (d1, recal1) = ctrl.next_deadline(1_005_000_000, 0);
        assert_eq!(d1, 1_000_000_000 + uncapped);
        assert!(!recal1);
    }

    #[test]
    fn controller_recovers_after_hitch_without_multi_frame_stalls() {
        let mut ctrl = Controller::default();
        let mut now = 1_000 * ONE_MS_NS;
        for _ in 0..8 {
            ctrl.on_frame(8 * ONE_MS_NS, 0);
            let (deadline, _) = ctrl.next_deadline(now, 0);
            now = now.max(deadline) + 8 * ONE_MS_NS;
        }
        // A 250 ms hitch must clamp `next_deadline` and `prev_input_begin` to
        // `now + MAX_SLEEP_NS` instead of drifting further into the future.
        ctrl.on_frame(250 * ONE_MS_NS, 250 * ONE_MS_NS);
        let (hitch_deadline, _) = ctrl.next_deadline(now, 0);
        assert!(
            hitch_deadline <= now + MAX_SLEEP_NS,
            "deadline drifted past MAX_SLEEP_NS: +{} ms",
            hitch_deadline.saturating_sub(now) / ONE_MS_NS
        );
        assert_eq!(ctrl.prev_input_begin, hitch_deadline);
        now = now.max(hitch_deadline.min(now + MAX_SLEEP_NS));

        // Once GPU frame time returns to 8 ms, no subsequent frame may stall at 100 ms.
        let mut last_sleep = u64::MAX;
        for step in 0..6 {
            ctrl.on_frame(8 * ONE_MS_NS, 0);
            let (deadline, _) = ctrl.next_deadline(now, 0);
            let sleep = deadline.saturating_sub(now);
            assert!(
                sleep < MAX_SLEEP_NS,
                "frame {step} after hitch stalled at {} ms",
                sleep / ONE_MS_NS
            );
            now = now.max(deadline);
            last_sleep = sleep;
        }
        assert!(
            last_sleep <= 12 * ONE_MS_NS,
            "expected convergence near 8 ms, got {last_sleep}"
        );
    }

    #[test]
    fn auto_mode_suspends_for_frame_generation_while_on_forces_pacer() {
        assert!(should_suspend(Mode::Off, false, false));
        assert!(!should_suspend(Mode::Auto, false, false));
        assert!(should_suspend(Mode::Auto, true, false));
        assert!(should_suspend(Mode::Auto, false, true));
        assert!(!should_suspend(Mode::On, false, true));
        assert!(should_suspend(Mode::On, true, false));
    }

    #[test]
    fn calibration_clamps_extreme_timestamps_and_metrics_ignore_invalid_pairs() {
        let cal_hi = Calibration::new(0, u64::MAX - 10, 10.0);
        assert_eq!(cal_hi.device_to_host_ns(1_000), i64::MAX);
        let cal_lo = Calibration::new(1u64 << 62, 0, 10.0);
        assert_eq!(cal_lo.device_to_host_ns(0), i64::MIN);

        let cal = Calibration::new(0, 0, 10.0);
        let slots = [
            QuerySlot { slot: 0, submit_ts: 1_000_000 },
            QuerySlot { slot: 1, submit_ts: 2_000_000 },
            QuerySlot { slot: 2, submit_ts: 1_000_000 },
        ];
        // (0, 0) and inverted (500_000, 400_000) must not poison `min_delay`.
        let pairs = [(0, 0), (500_000, 400_000), (400_000, 900_000)];
        let (busy, min_delay) = compute_frame_metrics(&slots, &pairs, &cal).unwrap();
        assert_eq!(busy, 5 * ONE_MS_NS);
        assert_eq!(min_delay, 3 * ONE_MS_NS);
    }
}
