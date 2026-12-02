//! Opt-in off-thread `Present` handoff for DLSS Frame Generation (`VICTORY_PRESENT_SENT=1`).
//!
//! When DLSS Frame Generation proxies the swap chain, `Present` blocks until
//! the GPU completes the frame and generated frame. Offloading that blocking call
//! (and post-present bookkeeping) onto the `victory-send` worker allows the
//! submission loop to prepare subsequent frame work in parallel and publish it
//! behind the pending present without changing GPU submission ordering.
//! Kept opt-in (off by default) and disabled alongside `VICTORY_SUBMIT_SPLIT=1`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use windows::Win32::Graphics::Dxgi::IDXGISwapChain3;

/// Whether `Present` with DLSS Frame Generation is handed to the `victory-send`
/// worker (`VICTORY_PRESENT_SENT=1`, opt-in and off by default). Requires the
/// same relay/send prerequisites as [`super::split_send`] and stays disabled when
/// `VICTORY_SUBMIT_SPLIT` is active.
pub(super) fn on() -> bool {
    crate::asked_for!("VICTORY_PRESENT_SENT") && !super::split_send() && super::can_publish()
}

/// A frame-generation `Present` published for `victory-send`.
pub(super) struct Showing {
    pub(super) chain: IDXGISwapChain3,
    pub(super) tearing: bool,
    pub(super) frame: u64,
    pub(super) presenting: Option<crate::streamline::Presenting>,
    pub(super) called: Option<Instant>,
}

// SAFETY: The swap chain is touched by one thread at a time (`Host::present_placed`
// and `Host::drop_presenter` call `wait_sent()` before accessing the presenter
// lock or swap chain), and the Streamline `Presenting` token transfers solely to
// the `victory-send` worker.
unsafe impl Send for Showing {}

/// Presents published (`[0]`), total microseconds in `Present` + post-work
/// (`[1]`), and late submissions published behind a pending present (`[2]`).
pub(super) static STATS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Emits per-frame `VICTORY_PRESENT_SENT` diagnostics into the frame-rate log.
pub(super) fn log(frames: f64) {
    let [shows, show_us, behind] = [0, 1, 2].map(|i| STATS[i].swap(0, Ordering::Relaxed) as f64 / frames);
    if shows > 0.0 {
        tracing::info!(
            "presents called by the thread that sends, per frame (VICTORY_PRESENT_SENT=1): {shows:.2}, {:.2} ms in the call and \
             what follows it; {behind:.1} submissions prepared meanwhile and published behind one",
            show_us / 1000.0
        );
    }
}
