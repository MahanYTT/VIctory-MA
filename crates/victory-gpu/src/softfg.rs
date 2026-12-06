//! Software-paced frame generation driver (`victory-softfg`) for plain
//! non-proxied `IDXGISwapChain3` presentation. Drives two opt-in backends:
//!
//! - **MVFG** (`VICTORY_MVFG=1`): built-in motion-vector + depth interpolation
//!   ([`crate::mvfg`]), 2x–4x, zero external DLLs, works on any D3D12 GPU.
//! - **DittoSR** (`VICTORY_DITTOSR_FG=1`): external FidelityFX provider DLL
//!   ([`crate::streamline::ditto`]), 2x, loaded from `dittosr\amd_fidelityfx_dx12.dll`
//!   or `VICTORY_DITTOSR_PATH`.
//!
//! Both backends feed the pre-HUD picture (`hudless`) when available and stamp
//! the unmoved game UI + F1/F3 overlay back over each generated frame via
//! [`crate::mvfg::interface`].
//!
//! Presentation ordering & thread safety:
//! 1. [`catch_up`] runs on the presenter thread *before* `GetCurrentBackBufferIndex()`,
//!    draining any pending real (`Kept`) frame from the previous title frame so
//!    `victory-softfg` never touches the swap chain concurrently with the host.
//! 2. [`before_present`] records capture + frame generation + `CopyResource(back, generated[0])`
//!    directly onto the presenter's open copy command list `copy`.
//! 3. The host executes `copy` and calls `Present` to show `generated[0]` immediately.
//! 4. [`schedule_rest`] signals our fence on the queue and enqueues the remaining
//!    generated frames (`generated[1..]`) and the real frame (`Kept`) at even steps
//!    of the smoothed title frame interval; `victory-softfg` presents them on time,
//!    anchored to GPU completion of `generated[0]` (`VICTORY_FG_PACE_MADE`, on by default).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

use crate::host::{Host, HostList, transition};
use crate::mvfg;
use crate::streamline::ditto;

const FAILURES_TO_GIVE_UP: u32 = 8;
const MIN_INTERVAL: Duration = Duration::from_millis(4);
const MAX_INTERVAL: Duration = Duration::from_millis(200);
const DEFAULT_INTERVAL: Duration = Duration::from_micros(33_333);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Backend {
    None = 0,
    Mvfg = 1,
    Ditto = 2,
}

impl Backend {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Backend::Mvfg,
            2 => Backend::Ditto,
            _ => Backend::None,
        }
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Backend::None => "none",
            Backend::Mvfg => "MVFG",
            Backend::Ditto => "DittoSR",
        }
    }

    pub(crate) const fn max_total_x(self) -> u32 {
        match self {
            Backend::None => 1,
            Backend::Mvfg => mvfg::MOST + 1, // 4x
            Backend::Ditto => 2,             // 2x
        }
    }
}

static ARMED: AtomicU8 = AtomicU8::new(0);
static GIVEN_UP: AtomicBool = AtomicBool::new(false);
/// Total frames shown per rendered frame on the last present (`0` when idle/off, `2..=4`).
static ACTIVE_PER: AtomicU32 = AtomicU32::new(0);
static GENERATED_COUNT: AtomicU64 = AtomicU64::new(0);
static FAILED_COUNT: AtomicU64 = AtomicU64::new(0);
static LATE_COUNT: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
    Generated(usize),
    Kept,
}

struct PictureSet {
    size: [u32; 2],
    format: DXGI_FORMAT,
    kept: ID3D12Resource,
    hudless: Option<ID3D12Resource>,
    generated: Vec<ID3D12Resource>,
    /// Highest fence value whose submitted list reads or writes this set.
    in_flight: AtomicU64,
}

// SAFETY: D3D12 textures are free-threaded; retirement fence value is atomic.
unsafe impl Send for PictureSet {}
// SAFETY: as above.
unsafe impl Sync for PictureSet {}

impl PictureSet {
    fn make(device: &ID3D12Device, size: [u32; 2], format: DXGI_FORMAT, count: usize, want_hudless: bool) -> Result<Arc<Self>, String> {
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let storage_fmt = mvfg::write_format(format);
        let mk = |flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES, what: &str| -> Result<ID3D12Resource, String> {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(size[0].max(1)),
                Height: size[1].max(1),
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: storage_fmt,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: flags,
                ..Default::default()
            };
            let mut res: Option<ID3D12Resource> = None;
            // SAFETY: live device, default heap, valid 2D texture descriptor.
            unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut res) }
                .map_err(|e| format!("{what} allocation failed ({e})"))?;
            res.ok_or_else(|| format!("{what} allocation returned null"))
        };
        let kept = mk(D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_SOURCE, "softfg kept")?;
        let hudless = if want_hudless {
            Some(mk(D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, "softfg hudless")?)
        } else {
            None
        };
        let mut generated = Vec::with_capacity(count);
        for _ in 0..count {
            generated.push(mk(
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                "softfg generated",
            )?);
        }
        Ok(Arc::new(PictureSet {
            size,
            format,
            kept,
            hudless,
            generated,
            in_flight: AtomicU64::new(0),
        }))
    }

    fn matches(&self, size: [u32; 2], format: DXGI_FORMAT, count: usize, want_hudless: bool) -> bool {
        self.size == size
            && self.format == format
            && self.generated.len() == count
            && (!want_hudless || self.hudless.is_some())
    }
}

struct OwnList {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    sent: u64,
}

// SAFETY: command allocators/lists are only touched while holding `STATE`.
unsafe impl Send for OwnList {}

enum Engine {
    Mvfg(mvfg::Context),
    Ditto(ditto::Context),
}

struct PendingSchedule {
    pictures: Arc<PictureSet>,
    count: usize,
    total_x: u32,
}

struct State {
    fence: ID3D12Fence,
    sent: u64,
    lists: Vec<OwnList>,
    pool: Vec<Arc<PictureSet>>,
    engine: Option<Engine>,
    current: Option<Arc<PictureSet>>,
    pending: Option<PendingSchedule>,
    hudless_read: Option<Arc<crate::streamline::HudlessSlot>>,
    swap_chain: Option<IDXGISwapChain3>,
    tearing: bool,
    waiting: VecDeque<(Instant, Shown)>,
    anchor: Option<(u64, Instant)>,
    last_present: Option<Instant>,
    interval: Duration,
    reset_next: bool,
    failures: u32,
}

// SAFETY: accessed exclusively under `STATE` mutex.
unsafe impl Send for State {}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static WAITING: Condvar = Condvar::new();

fn env_on(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| v.trim() == "1")
}

fn pace_from_made() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_FG_PACE_MADE").ok().is_none_or(|v| v.trim() != "0"))
}

fn hudless_allowed() -> bool {
    std::env::var("VICTORY_FRAMEGEN_HUDLESS").ok().is_none_or(|v| v.trim() != "0")
}

/// Checks `VICTORY_MVFG` / `VICTORY_DITTOSR_FG` at startup and arms the selected
/// software-paced backend (returns `true` if armed and ready to intercept inputs).
/// Never runs if DLSS-G or AMD FSR FG is active.
pub fn init_from_env() -> bool {
    if backend() != Backend::None {
        return true;
    }
    let ask_mvfg = env_on("VICTORY_MVFG");
    let ask_ditto = env_on("VICTORY_DITTOSR_FG");
    if !ask_mvfg && !ask_ditto {
        return false;
    }
    let chosen = if ask_ditto {
        match ditto::init() {
            Ok(()) => {
                tracing::info!("DittoSR frame generation: armed (2x, software-paced, HUD re-composite enabled)");
                Backend::Ditto
            }
            Err(why) => {
                tracing::warn!("DittoSR frame generation: {why}; staying off");
                if ask_mvfg {
                    tracing::info!("MVFG frame generation: armed as fallback (2x–4x, software-paced)");
                    Backend::Mvfg
                } else {
                    return false;
                }
            }
        }
    } else {
        tracing::info!("MVFG frame generation: armed (2x–4x, vendor-agnostic, software-paced)");
        Backend::Mvfg
    };
    ARMED.store(chosen as u8, Release);
    crate::streamline::enable_hudless_if(hudless_allowed());
    spawn_pacer();
    true
}

#[inline]
pub(crate) fn backend() -> Backend {
    if GIVEN_UP.load(Relaxed) {
        return Backend::None;
    }
    Backend::from_u8(ARMED.load(Acquire))
}

#[inline]
pub(crate) fn armed() -> bool {
    backend() != Backend::None
}

/// Whether `streamline` should note depth & motion vectors from upscaling passes.
#[inline]
pub(crate) fn noting() -> bool {
    armed() && !crate::streamline::swap_chain_is_proxied() && !crate::streamline::fsr::live_swap_chain()
}

/// Whether frame generation multiplier can be changed live in the F1 menu.
#[inline]
pub(crate) fn live() -> bool {
    noting()
}

/// Whether the title's pre-HUD scene copy should be taken for [`mvfg::interface`].
#[inline]
pub(crate) fn wants_hudless() -> bool {
    noting() && hudless_allowed() && wanted_total_x() >= 2
}

/// Live multiplier requested (`0` = off, `2..=4` for MVFG, `2` for DittoSR).
pub(crate) fn wanted_total_x() -> u32 {
    let b = backend();
    if b == Backend::None {
        return 0;
    }
    let raw = crate::streamline::framegen_wanted();
    if raw < 2 { 0 } else { raw.clamp(2, b.max_total_x()) }
}

/// Reading reported to F3 telemetry and the top-corner FPS pill.
pub(crate) fn reading() -> Option<(Backend, u32)> {
    let b = backend();
    let per = ACTIVE_PER.load(Relaxed);
    (b != Backend::None && per >= 2).then_some((b, per))
}

fn spawn_pacer() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("victory-softfg".to_owned())
            .spawn(pacer_loop);
    });
}

fn smooth_interval(prev: Duration, sample: Duration) -> Duration {
    let clamped = sample.clamp(MIN_INTERVAL, MAX_INTERVAL);
    let us = (prev.as_micros() * 3 + clamped.as_micros()) / 4;
    Duration::from_micros(us as u64).clamp(MIN_INTERVAL, MAX_INTERVAL)
}

fn take_due(waiting: &mut VecDeque<(Instant, Shown)>, now: Instant) -> Option<(Shown, u64)> {
    let mut picked = None;
    let mut skipped = 0u64;
    while waiting.front().is_some_and(|(at, _)| *at <= now) {
        let (_, item) = waiting.pop_front()?;
        if picked.is_some() {
            skipped += 1;
        }
        picked = Some(item);
    }
    picked.map(|item| (item, skipped))
}

impl State {
    fn new(device: &ID3D12Device) -> Option<Self> {
        // SAFETY: plain fence creation on live host device.
        let fence = unsafe { device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
        Some(State {
            fence,
            sent: 0,
            lists: Vec::new(),
            pool: Vec::new(),
            engine: None,
            current: None,
            pending: None,
            hudless_read: None,
            swap_chain: None,
            tearing: false,
            waiting: VecDeque::new(),
            anchor: None,
            last_present: None,
            interval: DEFAULT_INTERVAL,
            reset_next: true,
            failures: 0,
        })
    }

    fn completed(&self) -> u64 {
        // SAFETY: live fence object.
        unsafe { self.fence.GetCompletedValue() }
    }

    fn signal(&mut self, queue: &ID3D12CommandQueue) -> u64 {
        let next = self.sent + 1;
        // SAFETY: live direct queue and fence.
        if unsafe { queue.Signal(&self.fence, next) }.is_ok() {
            self.sent = next;
        }
        self.sent
    }

    fn wait_idle(&self) {
        if self.sent == 0 || self.completed() >= self.sent {
            return;
        }
        // SAFETY: win32 auto-reset event waited until fence reaches `self.sent` (bounded 2s).
        unsafe {
            let ev = windows_sys::Win32::System::Threading::CreateEventW(
                std::ptr::null(),
                0,
                0,
                std::ptr::null(),
            );
            if !ev.is_null() {
                if self.fence.SetEventOnCompletion(self.sent, windows::Win32::Foundation::HANDLE(ev)).is_ok() {
                    windows_sys::Win32::System::Threading::WaitForSingleObject(ev, 2000);
                }
                windows_sys::Win32::Foundation::CloseHandle(ev);
            }
        }
    }

    fn acquire_pictures(
        &mut self,
        device: &ID3D12Device,
        size: [u32; 2],
        format: DXGI_FORMAT,
        count: usize,
        want_hudless: bool,
    ) -> Result<Arc<PictureSet>, String> {
        let done = self.completed();
        self.pool.retain(|p| {
            p.matches(size, format, count, want_hudless) || p.in_flight.load(Acquire) > done
        });
        if let Some(reused) = self.pool.iter().find(|p| {
            Arc::strong_count(p) == 1
                && p.matches(size, format, count, want_hudless)
                && p.in_flight.load(Acquire) <= done
        }) {
            return Ok(reused.clone());
        }
        let fresh = PictureSet::make(device, size, format, count, want_hudless)?;
        if self.pool.len() < 4 {
            self.pool.push(fresh.clone());
        }
        Ok(fresh)
    }

    fn show(&mut self, host: &Host, shown: Shown) {
        let (Some(pictures), Some(swap_chain)) = (self.current.clone(), self.swap_chain.clone()) else {
            return;
        };
        let source = match shown {
            Shown::Kept => &pictures.kept,
            Shown::Generated(i) => match pictures.generated.get(i) {
                Some(t) => t,
                None => &pictures.kept,
            },
        };
        // SAFETY: swap chain access is serialized under `STATE` and drained via `catch_up`.
        let back = unsafe {
            let idx = swap_chain.GetCurrentBackBufferIndex();
            swap_chain.GetBuffer::<ID3D12Resource>(idx)
        };
        let Ok(back) = back else { return };
        let done = self.completed();
        let list_idx = match self.lists.iter().position(|l| l.sent <= done) {
            Some(i) => i,
            None => {
                // SAFETY: plain direct allocator and command list creation on live host device.
                let created = unsafe {
                    (|| -> windows::core::Result<OwnList> {
                        let allocator: ID3D12CommandAllocator =
                            host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                        let list: ID3D12GraphicsCommandList =
                            host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                        list.Close()?;
                        Ok(OwnList { allocator, list, sent: 0 })
                    })()
                };
                match created {
                    Ok(ol) => {
                        self.lists.push(ol);
                        self.lists.len() - 1
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "softfg: could not allocate pacer command list");
                        return;
                    }
                }
            }
        };
        let ol = &mut self.lists[list_idx];
        // SAFETY: `ol.sent <= done`, so GPU finished its prior run; `source` rests in `COPY_SOURCE`.
        let ok = unsafe {
            (|| -> windows::core::Result<()> {
                ol.allocator.Reset()?;
                ol.list.Reset(&ol.allocator, None)?;
                ol.list.ResourceBarrier(&[transition(
                    &back,
                    D3D12_RESOURCE_STATE_PRESENT,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )]);
                ol.list.CopyResource(&back, source);
                ol.list.ResourceBarrier(&[transition(
                    &back,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_PRESENT,
                )]);
                ol.list.Close()?;
                let cmd: ID3D12CommandList = ol.list.cast()?;
                host.queue().ExecuteCommandLists(&[Some(cmd)]);
                Ok(())
            })()
        };
        if let Err(e) = ok {
            tracing::warn!(error = %e, "softfg: pacer copy list failed");
            return;
        }
        let val = self.signal(host.queue());
        self.lists[list_idx].sent = val;
        pictures.in_flight.store(val, Release);
        let flags = if self.tearing { DXGI_PRESENT_ALLOW_TEARING } else { DXGI_PRESENT(0) };
        // SAFETY: serialized swap chain present on non-proxied flip-discard chain.
        let hr = unsafe { swap_chain.Present(0, flags) };
        if hr.is_err() && self.tearing {
            self.tearing = false;
            // SAFETY: fallback synchronized present without tearing flag.
            let _ = unsafe { swap_chain.Present(0, DXGI_PRESENT(0)) };
        }
    }

    fn catch_up_locked(&mut self, host: &Host) {
        self.anchor = None;
        if self.waiting.is_empty() {
            return;
        }
        let had_kept = self.waiting.iter().any(|(_, s)| *s == Shown::Kept);
        let dropped = self.waiting.len().saturating_sub(usize::from(had_kept)) as u64;
        self.waiting.clear();
        if dropped > 0 {
            LATE_COUNT.fetch_add(dropped, Relaxed);
        }
        if had_kept {
            self.show(host, Shown::Kept);
        }
    }

    fn record_failure(&mut self, backend: Backend, why: &str) {
        FAILED_COUNT.fetch_add(1, Relaxed);
        self.failures += 1;
        self.reset_next = true;
        ACTIVE_PER.store(0, Relaxed);
        if self.failures == 1 {
            tracing::warn!(backend = backend.name(), "frame generation failed: {why} (showing plain frame)");
        }
        if self.failures >= FAILURES_TO_GIVE_UP {
            GIVEN_UP.store(true, Release);
            tracing::error!(
                backend = backend.name(),
                failures = self.failures,
                "frame generation disabled for the rest of this run after repeated errors (last: {why})"
            );
        }
    }
}

/// Maximum fence-wait and schedule-shift budget for [`pacer_loop`]'s anchor.
///
/// [`after_present`] queues `Shown::Kept` at `interval * each / (each + 1)` after
/// the title's present, and [`pacer_loop`] adds the anchor shift to every waiting
/// entry. Capping the shift at `interval / (each + 1)` minus a small margin keeps
/// `Kept` strictly ahead of the next title present across 2x, 3x, and 4x.
fn anchor_wait_cap(interval: Duration, each: u32) -> Duration {
    let slot = interval / (each.max(1) + 1);
    let margin = Duration::from_millis(1).min(slot / 4);
    slot.saturating_sub(margin)
}

fn pacer_loop() {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if let Some(st) = guard.as_mut()
            && let Some((fence_val, since)) = st.anchor
        {
            let made = st.completed() >= fence_val;
            let took = since.elapsed();
            let each = (st.waiting.len() as u32)
                .max(ACTIVE_PER.load(Relaxed).saturating_sub(1))
                .max(1);
            let most = anchor_wait_cap(st.interval, each);
            if made || took >= most {
                st.anchor = None;
                let shift = took.min(most);
                for (at, _) in &mut st.waiting {
                    *at += shift;
                }
            } else {
                guard = WAITING
                    .wait_timeout(guard, Duration::from_micros(500))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                continue;
            }
        }
        let due = guard.as_ref().and_then(|st| st.waiting.front().map(|(at, _)| *at));
        guard = match due {
            None => WAITING.wait(guard).unwrap_or_else(|e| e.into_inner()),
            Some(at) => {
                let now = Instant::now();
                if at > now {
                    WAITING
                        .wait_timeout(guard, at - now)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                } else {
                    if let (Some(st), Some(host)) = (guard.as_mut(), crate::host::host())
                        && let Some((shown, skipped)) = take_due(&mut st.waiting, now)
                    {
                        if skipped > 0 {
                            LATE_COUNT.fetch_add(skipped, Relaxed);
                        }
                        st.show(host, shown);
                    }
                    guard
                }
            }
        };
    }
}

/// Flushes any pending real frame from the previous title present BEFORE the
/// presenter calls `GetCurrentBackBufferIndex()`, ensuring exclusive swap-chain ownership.
pub(crate) fn catch_up(host: &Host) {
    if !armed() {
        return;
    }
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(st) = guard.as_mut() {
        st.catch_up_locked(host);
    }
}

/// Records capture + frame generation onto the open present `copy` list while
/// `back` is in `COPY_DEST` (containing the finished frame + HUD + our overlay).
/// On success, `back` is overwritten with `generated[0]` (leaving it in `COPY_DEST`)
/// and the remaining generated frames + real frame are staged for [`schedule_rest`].
#[allow(clippy::too_many_arguments, reason = "device, swap chain, open copy list, back buffer, hudless source, and frame metadata")]
pub(crate) fn before_present(
    device: &ID3D12Device,
    swap_chain: &IDXGISwapChain3,
    copy: &HostList,
    back: &ID3D12Resource,
    size: [u32; 2],
    format: DXGI_FORMAT,
    hudless_src: Option<(&ID3D12Resource, D3D12_RESOURCE_STATES)>,
    two_planes: bool,
) {
    let backend = backend();
    if backend == Backend::None
        || crate::streamline::swap_chain_is_proxied()
        || crate::streamline::fsr::live_swap_chain()
    {
        ACTIVE_PER.store(0, Relaxed);
        return;
    }
    let line_ok = crate::queue::line_on();
    if !line_ok {
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.swap(true, Relaxed) {
            tracing::warn!(
                backend = backend.name(),
                "frame generation needs VICTORY_THIN=1 or VICTORY_ASYNC_SUBMIT=1; staying off"
            );
        }
        ACTIVE_PER.store(0, Relaxed);
        return;
    }
    let total_x = wanted_total_x();
    // Always drain `hudless_for` on 1-plane presents so stale copies never pile up.
    let mut hudless_lease = None;
    let pulled_hudless: Option<(ID3D12Resource, D3D12_RESOURCE_STATES)> = if two_planes {
        hudless_src.map(|(r, s)| (r.clone(), s))
    } else if let Some((base, _)) = hudless_src && crate::streamline::hudless_wanted() {
        hudless_lease = crate::streamline::hudless_for(base);
        hudless_lease.as_ref().map(|slot| (slot.texture.clone(), D3D12_RESOURCE_STATE_COPY_DEST))
    } else {
        None
    };
    let matching_hudless = pulled_hudless.filter(|(t, _)| {
        // SAFETY: live texture resource.
        let d = unsafe { t.GetDesc() };
        [d.Width as u32, d.Height] == size && mvfg::write_format(d.Format) == mvfg::write_format(format)
    });
    let fresh = crate::streamline::fresh_inputs().filter(|_| total_x >= 2);
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let Some(made) = State::new(device) else {
            ACTIVE_PER.store(0, Relaxed);
            return;
        };
        *guard = Some(made);
    }
    let Some(st) = guard.as_mut() else {
        return;
    };
    st.pending = None;
    let Some(inputs) = fresh else {
        if total_x < 2 {
            st.reset_next = true;
        }
        ACTIVE_PER.store(0, Relaxed);
        return;
    };

    let count = (total_x - 1).min(mvfg::MOST) as usize;
    let camera = inputs.camera;
    let render = match backend {
        Backend::Mvfg => camera.motion_size(),
        Backend::Ditto => camera.render,
        Backend::None => return,
    };
    if render[0] == 0 || render[1] == 0 || size[0] == 0 || size[1] == 0 {
        ACTIVE_PER.store(0, Relaxed);
        return;
    }

    // Create or recreate the backend context when output/render/flags change.
    let need_engine = match (&st.engine, backend) {
        (Some(Engine::Mvfg(ctx)), Backend::Mvfg) => !ctx.fits(size, format, render),
        (Some(Engine::Ditto(ctx)), Backend::Ditto) => {
            !ctx.fits(size, format, render, ditto::create_flags(&camera, format))
        }
        _ => true,
    };
    if need_engine {
        st.wait_idle();
        st.engine = None;
        let made = match backend {
            Backend::Mvfg => mvfg::Context::make(device, size, format, render).map(|ctx| {
                tracing::info!(
                    display = ?size,
                    render = ?render,
                    format = format.0,
                    mb = format_args!("{:.1}", ctx.memory as f64 / (1024.0 * 1024.0)),
                    "MVFG: context created"
                );
                Engine::Mvfg(ctx)
            }),
            Backend::Ditto => {
                let flags = ditto::create_flags(&camera, format);
                ditto::Context::make(device, size, format, render, flags).map(|ctx| {
                    tracing::info!(
                        display = ?size,
                        render = ?render,
                        format = format.0,
                        flags = format_args!("{flags:#x}"),
                        mb = format_args!("{:.1}", ctx.memory as f64 / (1024.0 * 1024.0)),
                        "DittoSR: frame generation context created"
                    );
                    Engine::Ditto(ctx)
                })
            }
            Backend::None => return,
        };
        match made {
            Ok(engine) => {
                st.engine = Some(engine);
                st.reset_next = true;
            }
            Err(why) => {
                st.record_failure(backend, &why);
                return;
            }
        }
    }

    let use_hudless = matching_hudless.is_some() && mvfg::interface_ready(device);
    let pictures = match st.acquire_pictures(device, size, format, count, use_hudless) {
        Ok(p) => p,
        Err(why) => {
            st.record_failure(backend, &why);
            return;
        }
    };

    let list = &copy.list;
    copy.keep(&inputs.depth.0);
    copy.keep(&inputs.motion.0);
    copy.keep(&pictures.kept);
    for g in &pictures.generated {
        copy.keep(g);
    }
    if let Some((ref h, _)) = matching_hudless {
        copy.keep(h);
    }
    if let Some(ref h) = pictures.hudless {
        copy.keep(h);
    }

    let depth_before = D3D12_RESOURCE_STATES(inputs.depth.1 as i32);
    let motion_before = D3D12_RESOURCE_STATES(inputs.motion.1 as i32);
    let compute_read = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

    // SAFETY: open command list `copy`; `back` is in `COPY_DEST`; `pictures` rest in `COPY_SOURCE`
    // (`hudless` rests in `NON_PIXEL_SHADER_RESOURCE`); all states restored cleanly before return.
    let gen_result = unsafe {
        let mut pre = vec![
            transition(back, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE),
            transition(&pictures.kept, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST),
        ];
        if depth_before != compute_read {
            pre.push(transition(&inputs.depth.0, depth_before, compute_read));
        }
        if motion_before != compute_read {
            pre.push(transition(&inputs.motion.0, motion_before, compute_read));
        }
        for g in &pictures.generated {
            pre.push(transition(g, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS));
        }
        list.ResourceBarrier(&pre);
        list.CopyResource(&pictures.kept, back);

        let mut bare_tex: Option<&ID3D12Resource> = None;
        if use_hudless
            && let (Some((src_h, src_state)), Some(dst_h)) = (&matching_hudless, pictures.hudless.as_ref())
        {
            let mut hpre = vec![transition(dst_h, compute_read, D3D12_RESOURCE_STATE_COPY_DEST)];
            if *src_state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                hpre.push(transition(src_h, *src_state, D3D12_RESOURCE_STATE_COPY_SOURCE));
            }
            list.ResourceBarrier(&hpre);
            list.CopyResource(dst_h, src_h);
            let mut hpost = vec![transition(dst_h, D3D12_RESOURCE_STATE_COPY_DEST, compute_read)];
            if *src_state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                hpost.push(transition(src_h, D3D12_RESOURCE_STATE_COPY_SOURCE, *src_state));
            }
            list.ResourceBarrier(&hpost);
            bare_tex = Some(dst_h);
        }

        list.ResourceBarrier(&[
            transition(&pictures.kept, D3D12_RESOURCE_STATE_COPY_DEST, compute_read),
            transition(back, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST),
        ]);

        let reset = st.reset_next || camera.reset;
        let scene_in = bare_tex.unwrap_or(&pictures.kept);
        let res = match st.engine.as_ref() {
            Some(Engine::Mvfg(ctx)) => {
                let frame = mvfg::Frame {
                    depth: &inputs.depth.0,
                    vectors: &inputs.motion.0,
                    picture: scene_in,
                    outputs: &pictures.generated,
                    size,
                    format,
                    render,
                    vectors_scale: camera.motion_scale,
                    planes: [camera.near, camera.far],
                    depth_inverted: camera.depth_inverted(),
                    reset,
                };
                ctx.generate(device, list, &frame)
            }
            Some(Engine::Ditto(ctx)) => {
                let frame = ditto::Frame {
                    swap_chain: swap_chain.as_raw(),
                    depth: &inputs.depth.0,
                    vectors: &inputs.motion.0,
                    picture: scene_in,
                    hudless: bare_tex,
                    output: &pictures.generated[0],
                    size,
                    format,
                    camera,
                    frame_ms: inputs.frame_ms,
                    reset,
                };
                ctx.generate(list, &frame)
            }
            None => Err("no engine context".to_owned()),
        };

        if res.is_ok()
            && let Some(bare) = bare_tex
            && let Err(why) = mvfg::interface(device, list, &pictures.kept, bare, &pictures.generated, size, format)
        {
            static SAID_UI: AtomicBool = AtomicBool::new(false);
            if !SAID_UI.swap(true, Relaxed) {
                tracing::warn!(backend = backend.name(), "HUD re-composite skipped: {why}");
            }
        }

        let mut post = Vec::with_capacity(count + 3);
        post.push(transition(&pictures.kept, compute_read, D3D12_RESOURCE_STATE_COPY_SOURCE));
        for g in &pictures.generated {
            post.push(transition(g, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE));
        }
        if depth_before != compute_read {
            post.push(transition(&inputs.depth.0, compute_read, depth_before));
        }
        if motion_before != compute_read {
            post.push(transition(&inputs.motion.0, compute_read, motion_before));
        }
        list.ResourceBarrier(&post);

        if res.is_ok() {
            // Put generated frame 0 into `back` so the host's upcoming Present shows it first.
            list.CopyResource(back, &pictures.generated[0]);
        }
        res
    };

    if use_hudless {
        st.hudless_read = hudless_lease;
    }
    if let Err(why) = gen_result {
        st.record_failure(backend, &why);
        return;
    }

    st.failures = 0;
    st.reset_next = false;
    GENERATED_COUNT.fetch_add(count as u64, Relaxed);
    static LOGGED_FIRST: AtomicBool = AtomicBool::new(false);
    if !LOGGED_FIRST.swap(true, Relaxed) {
        tracing::info!(
            backend = backend.name(),
            total_x,
            display = ?size,
            render = ?render,
            hudless = use_hudless,
            "frame generation: first generated frame recorded"
        );
    }
    st.pending = Some(PendingSchedule { pictures, count, total_x });
}

/// Signals our fence and schedules `generated[1..]` + `Kept` on `victory-softfg`
/// right after the host submits `copy` and calls `Present` for `generated[0]`.
pub(crate) fn schedule_rest(host: &Host, swap_chain: &IDXGISwapChain3, tearing: bool) {
    if !armed() {
        return;
    }
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(st) = guard.as_mut() else { return };
    if let Some(slot) = st.hudless_read.take() {
        crate::streamline::retain_hudless_after_present(slot);
    }
    let Some(pending) = st.pending.take() else { return };

    let now = Instant::now();
    if let Some(prev) = st.last_present.replace(now) {
        st.interval = smooth_interval(st.interval, now.saturating_duration_since(prev));
    }
    let val = st.signal(host.queue());
    pending.pictures.in_flight.store(val, Release);
    st.current = Some(pending.pictures);
    st.swap_chain = Some(swap_chain.clone());
    st.tearing = tearing;
    st.waiting.clear();
    st.anchor = pace_from_made().then_some((val, now));

    let slots = (pending.count + 1) as u32;
    let step = st.interval / slots;
    for k in 1..pending.count {
        st.waiting.push_back((now + step * (k as u32), Shown::Generated(k)));
    }
    st.waiting.push_back((now + step * (pending.count as u32), Shown::Kept));
    ACTIVE_PER.store(pending.total_x, Relaxed);
    drop(guard);
    WAITING.notify_one();
}

/// Drains pending frames and releases swap-chain/context resources before `ResizeBuffers`
/// or presenter drop.
pub(crate) fn resizing() {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(st) = guard.as_mut() else { return };
    st.waiting.clear();
    st.pending = None;
    st.anchor = None;
    st.wait_idle();
    st.current = None;
    st.swap_chain = None;
    st.pool.clear();
    if let Some(Engine::Mvfg(ctx)) = st.engine.as_ref() {
        ctx.invalidate_history();
    }
    st.engine = None;
    st.reset_next = true;
    ACTIVE_PER.store(0, Relaxed);
}

/// Clean shutdown on restart/exit.
pub(crate) fn shutdown() {
    resizing();
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
    ARMED.store(0, Release);
    ACTIVE_PER.store(0, Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_smoothing_clamps_outliers_and_converges() {
        let base = Duration::from_millis(33);
        assert_eq!(smooth_interval(base, Duration::from_secs(5)), Duration::from_micros((33_000 * 3 + 200_000) / 4));
        assert_eq!(smooth_interval(base, Duration::from_millis(0)), Duration::from_micros((33_000 * 3 + 4_000) / 4));
        let mut cur = Duration::from_millis(33);
        for _ in 0..20 {
            cur = smooth_interval(cur, Duration::from_millis(16));
        }
        assert!(cur.as_millis().abs_diff(16) <= 1, "cur={cur:?}");
    }

    #[test]
    fn take_due_skips_stale_frames_and_returns_newest_due() {
        let now = Instant::now();
        let mut q = VecDeque::from([
            (now - Duration::from_millis(10), Shown::Generated(1)),
            (now - Duration::from_millis(2), Shown::Kept),
            (now + Duration::from_millis(12), Shown::Generated(2)),
        ]);
        assert_eq!(take_due(&mut q, now), Some((Shown::Kept, 1)));
        assert_eq!(q.len(), 1);
        assert_eq!(take_due(&mut q, now), None);
    }

    #[test]
    fn backend_limits_match_spec() {
        assert_eq!(Backend::Mvfg.max_total_x(), 6);
        assert_eq!(Backend::Ditto.max_total_x(), 2);
        assert_eq!(Backend::None.max_total_x(), 1);
    }

    #[test]
    fn anchor_wait_cap_keeps_kept_before_next_present_across_multipliers() {
        // 2x at 30 fps (33.33 ms): slot = 16.66 ms, cap = 15.66 ms (> quarter-interval 8.33 ms).
        let cap_2x = anchor_wait_cap(Duration::from_micros(33_333), 1);
        assert_eq!(cap_2x, Duration::from_nanos(15_666_500));

        for &interval_us in &[16_667u64, 33_333, 50_000, 100_000] {
            let interval = Duration::from_micros(interval_us);
            for each in 1..=3 {
                let kept_offset = (interval / (each + 1)) * each;
                let cap = anchor_wait_cap(interval, each);
                assert!(
                    kept_offset + cap < interval,
                    "interval={interval:?} each={each}: kept={kept_offset:?} + cap={cap:?} >= {interval:?}"
                );
            }
        }
    }
}
