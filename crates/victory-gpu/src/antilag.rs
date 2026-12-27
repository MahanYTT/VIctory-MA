//! AMD Radeon Anti-Lag 2 (the F10 menu's option, or `VICTORY_ANTI_LAG=1`; off
//! by default): asks the AMD driver (`amdxc64.dll`,
//! `AmdExtD3DCreateInterface`) to pace each frame's game tick right before
//! the title reads input.
//!
//! The SDK asks for its `Update` immediately before the application reads
//! the frame's input, which for this title is the start of a game tick on
//! its update thread (`apps/victory` `hooks::ingame_ticking`, before
//! `reflex::tick_begin`). Outside the game (menus, the loading screen)
//! no tick runs and the driver is not called: the last mode it was given
//! stands until the next tick.
//!
//! - Off by default: nothing is looked for, loaded or called until the
//!   option is asked for ([`set`], from the settings at start or from the
//!   menu while the title runs).
//! - Automatically off while frame generation runs (Anti-Lag 2 and
//!   generated frames both pace the queue).
//! - A silent no-op, logged once, when the AMD driver extension is
//!   unavailable.
//!
//! Windows only; on other targets the module is empty.

#![cfg(windows)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, PoisonError};

use windows::Win32::Foundation::{S_FALSE, S_OK};
use windows::core::{GUID, HRESULT, Interface};

/// `IAmdExtAntiLagApi` (`44085fbe-e839-40c5-bf38-0ebc5ab4d0a6`).
const IID_ANTI_LAG: GUID = GUID::from_u128(0x44085fbe_e839_40c5_bf38_0ebc5ab4d0a6);

/// SDK `APIData_v1`: 32 bytes.
#[repr(C)]
struct ApiDataV1 {
    size: u32,
    version: u32,
    /// [`MODE_ON`] or [`MODE_OFF`].
    mode: u32,
    control: *const u8,
    control_len: u32,
    max_fps: u32,
}
const _: () = {
    assert!(std::mem::size_of::<ApiDataV1>() == 32);
    assert!(std::mem::offset_of!(ApiDataV1, size) == 0);
    assert!(std::mem::offset_of!(ApiDataV1, version) == 4);
    assert!(std::mem::offset_of!(ApiDataV1, mode) == 8);
    assert!(std::mem::offset_of!(ApiDataV1, control) == 16);
    assert!(std::mem::offset_of!(ApiDataV1, control_len) == 24);
    assert!(std::mem::offset_of!(ApiDataV1, max_fps) == 28);
};

/// The SDK's modes (`ffx_antilag2_dx12.h`: 0 quiet, 1 on, 2 off).
const MODE_ON: u32 = 1;
const MODE_OFF: u32 = 2;

/// SDK `APIData_v2`: the frame generation markers, 176 bytes.
#[repr(C)]
struct ApiDataV2 {
    size: u32,
    version: u32,
    flags: u32,
    frame: u64,
    reserved: [u64; 19],
}
const _: () = {
    assert!(std::mem::size_of::<ApiDataV2>() == 176);
    assert!(std::mem::offset_of!(ApiDataV2, size) == 0);
    assert!(std::mem::offset_of!(ApiDataV2, version) == 4);
    assert!(std::mem::offset_of!(ApiDataV2, flags) == 8);
    assert!(std::mem::offset_of!(ApiDataV2, frame) == 16);
};

/// `APIData_v2::Flags` bits.
const SIGNAL_FG_FRAME_TYPE: u32 = 1 << 2;
const IS_INTERPOLATED_FRAME: u32 = 1 << 3;
const SIGNAL_END_OF_FRAME: u32 = 1 << 5;

impl ApiDataV1 {
    fn mode(mode: u32) -> ApiDataV1 {
        ApiDataV1 { size: 32, version: 1, mode, control: std::ptr::null(), control_len: 0, max_fps: 0 }
    }
}

impl ApiDataV2 {
    fn marker(flags: u32) -> ApiDataV2 {
        ApiDataV2 { size: std::mem::size_of::<ApiDataV2>() as u32, version: 2, flags, frame: 0, reserved: [0; 19] }
    }
}

/// `IUnknown` + `Update`.
#[repr(C)]
struct Vtbl {
    _query: usize,
    _add_ref: usize,
    release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    update: unsafe extern "system" fn(this: *mut c_void, data: *mut c_void) -> HRESULT,
}

struct Api(*mut c_void);
// SAFETY: driver interface is invoked serially under GIVING, matching SDK rules.
unsafe impl Send for Api {}
// SAFETY: shared through the OnceLock; every call on it (`update`) is made
// with GIVING held, so no two overlap.
unsafe impl Sync for Api {}

impl Api {
    /// `UpdateAntiLagState` takes settings to change state or null to pace the frame.
    fn update(&self, data: Option<&mut ApiDataV1>) -> HRESULT {
        let ptr = data.map_or(std::ptr::null_mut(), std::ptr::from_mut);
        // SAFETY: AmdExtD3DCreateInterface returned a live interface with this
        // vtable. The SDK accepts null or a writable record valid through the call.
        unsafe {
            let vtbl = *(self.0 as *const *const Vtbl);
            ((*vtbl).update)(self.0, ptr.cast())
        }
    }

    /// Sends an `APIData_v2` frame generation marker through the same entry point.
    fn mark(&self, flags: u32) -> HRESULT {
        let mut data = ApiDataV2::marker(flags);
        // SAFETY: as `update`, with a v2 record the SDK header defines.
        unsafe {
            let vtbl = *(self.0 as *const *const Vtbl);
            ((*vtbl).update)(self.0, (&mut data as *mut ApiDataV2).cast())
        }
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        // SAFETY: `Api` owns the one reference AmdExtD3DCreateInterface handed
        // out and releases it exactly once.
        unsafe {
            let vtbl = *(self.0 as *const *const Vtbl);
            ((*vtbl).release)(self.0);
        }
    }
}

/// What the layer's settings ask for: off until they give a value (the
/// file, `VICTORY_ANTI_LAG`, or the F10 menu, through `victory_hle::settings`).
static WANTED: AtomicBool = AtomicBool::new(false);
/// The last mode the driver accepted, or [`NONE`] until the first success.
static GIVEN: AtomicU32 = AtomicU32::new(NONE);
static ASKED: AtomicBool = AtomicBool::new(false);
const NONE: u32 = u32::MAX;
/// Serializes the driver's calls (the SDK's are not to overlap).
static GIVING: Mutex<()> = Mutex::new(());
/// Consecutive `MODE_ON` refusals tolerated before stopping retries until
/// Anti-Lag 2 is toggled off and back on.
const MAX_ENABLE_REFUSALS: u32 = 3;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RefusalState {
    epoch: u64,
    count: u32,
    last_hr: Option<HRESULT>,
}

impl RefusalState {
    fn reset(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.count = 0;
        self.last_hr = None;
    }

    fn clear_refusals(&mut self) {
        self.count = 0;
        self.last_hr = None;
    }

    fn record(&mut self, hr: HRESULT) -> bool {
        let was_capped = self.is_capped();
        self.count = self.count.saturating_add(1).min(MAX_ENABLE_REFUSALS);
        self.last_hr = Some(hr);
        !was_capped && self.is_capped()
    }

    fn is_capped(&self) -> bool {
        self.count >= MAX_ENABLE_REFUSALS
    }

    fn capped_hr(&self) -> Option<HRESULT> {
        self.is_capped().then_some(self.last_hr).flatten()
    }
}

static REFUSAL: Mutex<RefusalState> = Mutex::new(RefusalState { epoch: 0, count: 0, last_hr: None });

/// Asks for Anti-Lag 2 (`on`) or for it off, from any thread at any time.
pub fn set(on: bool) {
    set_wanted(on, &WANTED, &REFUSAL);
}

fn set_wanted(on: bool, wanted: &AtomicBool, refusal: &Mutex<RefusalState>) {
    let mut state = refusal.lock().unwrap_or_else(PoisonError::into_inner);
    if wanted.swap(on, Relaxed) != on {
        state.reset();
    }
}

fn enable_refusal_reason(hr: HRESULT) -> String {
    format!("driver refused Anti-Lag 2 initialization ({hr:?})")
}

/// For the settings menu: how Anti-Lag 2 stands now.
pub fn status() -> String {
    if !wanted() {
        return String::new();
    }
    let api_state = API.get().map(|res| res.as_ref().map(|_| ()).map_err(String::as_str));
    status_for(true, api_state, fg_enabled(), GIVEN.load(Relaxed), &REFUSAL)
}

fn status_for(
    wanted: bool,
    api_state: Option<Result<(), &str>>,
    fg_enabled: bool,
    given: u32,
    refusal: &Mutex<RefusalState>,
) -> String {
    if !wanted {
        return String::new();
    }
    if let Some(Err(why)) = api_state {
        return format!("Not available: {why}");
    }
    if let Some(hr) = refusal.lock().unwrap_or_else(PoisonError::into_inner).capped_hr() {
        let why = enable_refusal_reason(hr);
        return format!("Not available: {why}");
    }
    if fg_enabled {
        return "Off while frame generation runs.".to_owned();
    }
    match api_state {
        Some(Ok(())) if given == MODE_ON => String::new(),
        _ => "Given to the driver at the title's next game tick.".to_owned(),
    }
}

pub(crate) fn should_run(wanted: bool, fg_enabled: bool) -> bool {
    wanted && !fg_enabled
}

fn wanted() -> bool {
    WANTED.load(Relaxed)
}

/// Whether frames are being generated by any generator (`crate::dlssfg` or `crate::xefg`).
fn fg_enabled() -> bool {
    crate::dlssfg::generated_each() != 0
        || crate::dlssfg::running().is_some()
        || crate::xefg::reserves_latency()
}

static API: OnceLock<Result<Api, String>> = OnceLock::new();

fn api(make: bool) -> Option<&'static Api> {
    let loaded = if make {
        API.get_or_init(|| {
            let made = crate::host::host()
                .map(|h| h.device.clone())
                .ok_or_else(|| "no host device".to_owned())
                .and_then(|device| create(&device));
            if let Err(why) = &made {
                tracing::info!("Anti-Lag 2 requested but unavailable: {why}");
            }
            made
        })
    } else {
        API.get()?
    };
    loaded.as_ref().ok()
}

fn create(device: &windows::Win32::Graphics::Direct3D12::ID3D12Device) -> Result<Api, String> {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    use windows::core::s;
    type Create = unsafe extern "system" fn(
        outer: *mut c_void,
        riid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT;
    // SAFETY: queries already-loaded AMD D3D12 user-mode driver DLL.
    let module = unsafe { GetModuleHandleA(s!("amdxc64.dll")) }
        .map_err(|_| "amdxc64.dll not loaded".to_owned())?;
    // SAFETY: resolves documented AMD extension factory export.
    let proc = unsafe { GetProcAddress(module, s!("AmdExtD3DCreateInterface")) }
        .ok_or_else(|| "driver does not export AmdExtD3DCreateInterface".to_owned())?;
    // SAFETY: matches AMD Anti-Lag 2 SDK factory signature.
    let create_fn: Create = unsafe { std::mem::transmute(proc) };
    let mut out = std::ptr::null_mut();
    // SAFETY: host D3D12 device passed as outer IUnknown; out is local stack storage.
    let hr = unsafe { create_fn(device.as_raw(), &IID_ANTI_LAG, &mut out) };
    if hr.is_err() || out.is_null() {
        return Err(format!("driver returned no IAmdExtAntiLagApi ({hr:?})"));
    }
    Ok(Api(out))
}

fn mark(flags: u32) {
    if !wanted() || GIVEN.load(Relaxed) != MODE_ON {
        return;
    }
    let Some(api) = api(false) else { return };
    let _one = GIVING.lock().unwrap_or_else(PoisonError::into_inner);
    let hr = api.mark(flags);
    if hr != S_OK {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::warn!(?hr, flags, "Anti-Lag 2: the driver refused a frame generation marker (said once)"));
    }
}

/// The title presents: its frame's work has been submitted (`MarkEndOfFrameRendering`).
pub(crate) fn end_of_frame() {
    mark(SIGNAL_END_OF_FRAME);
}

/// Just before one of frame generation's presents: whether its picture is a
/// generated one (`SetFrameGenFrameType`).
pub(crate) fn frame_type(generated: bool) {
    mark(SIGNAL_FG_FRAME_TYPE | if generated { IS_INTERPOLATED_FRAME } else { 0 });
}

/// One game tick's start, on the title's update thread, before the tick reads the pad.
pub fn tick_start() {
    let wanted = wanted();
    if !wanted && GIVEN.load(Relaxed) != MODE_ON {
        return;
    }
    let run = should_run(wanted, fg_enabled());
    let _one = GIVING.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(api) = api(run) else {
        return;
    };
    let hr = update_tick(wanted, run, &GIVEN, &ASKED, &REFUSAL, |data| api.update(data));
    if hr != S_OK {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::warn!(?hr, run, "Anti-Lag 2: the driver refused a tick's update (said once)"));
    }
}

fn update_tick(
    wanted: bool,
    run: bool,
    given: &AtomicU32,
    asked: &AtomicBool,
    refusal: &Mutex<RefusalState>,
    mut update: impl FnMut(Option<&mut ApiDataV1>) -> HRESULT,
) -> HRESULT {
    if !wanted {
        let mut state = refusal.lock().unwrap_or_else(PoisonError::into_inner);
        if state.count != 0 || state.last_hr.is_some() {
            state.reset();
        }
    }
    let previous = given.load(Relaxed);
    if !run && previous != MODE_ON {
        return S_OK;
    }
    let mode = if run { MODE_ON } else { MODE_OFF };
    if previous != mode {
        let seen_epoch = if mode == MODE_ON {
            let state = refusal.lock().unwrap_or_else(PoisonError::into_inner);
            if state.is_capped() {
                return S_OK;
            }
            Some(state.epoch)
        } else {
            None
        };
        let hr = update(Some(&mut ApiDataV1::mode(mode)));
        if hr != S_OK {
            if let Some(epoch) = seen_epoch {
                let newly_capped = {
                    let mut state = refusal.lock().unwrap_or_else(PoisonError::into_inner);
                    state.epoch == epoch && state.record(hr)
                };
                if newly_capped {
                    tracing::info!(
                        "Anti-Lag 2: stopping enable retries after {MAX_ENABLE_REFUSALS} consecutive refused attempts ({hr:?}); toggle off and on to retry"
                    );
                }
            }
            return hr;
        }
        if let Some(epoch) = seen_epoch {
            let mut state = refusal.lock().unwrap_or_else(PoisonError::into_inner);
            if state.epoch == epoch {
                state.clear_refusals();
            }
        }
        if previous == NONE {
            tracing::info!("Anti-Lag 2 active");
        } else if wanted != asked.load(Relaxed) {
            tracing::info!("Anti-Lag 2 {}", if run { "on" } else { "off" });
        } else {
            tracing::info!("Anti-Lag 2: frame generation {}", if run { "stopped, on again" } else { "started, off" });
        }
        asked.store(wanted, Relaxed);
        given.store(mode, Relaxed);
    }
    let hr = update(None);
    if hr == S_OK || hr == S_FALSE { S_OK } else { hr }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{E_FAIL, E_NOTIMPL};

    #[test]
    fn changes_mode_once_and_paces_each_tick_before_input() {
        let given = AtomicU32::new(NONE);
        let asked = AtomicBool::new(false);
        let refusal = Mutex::new(RefusalState::default());
        let mut calls = Vec::new();
        for fg in [true, false, false, true, true, false] {
            let hr = update_tick(true, should_run(true, fg), &given, &asked, &refusal, |data| {
                calls.push(data.map(|d| d.mode));
                S_OK
            });
            assert!(hr.is_ok());
        }
        assert_eq!(
            calls,
            [Some(MODE_ON), None, None, Some(MODE_OFF), None, Some(MODE_ON), None]
        );
        assert_eq!(given.load(Relaxed), MODE_ON);
    }

    #[test]
    fn refused_enables_stop_at_cap_and_surface_reason_in_status() {
        let given = AtomicU32::new(NONE);
        let asked = AtomicBool::new(false);
        let refusal = Mutex::new(RefusalState::default());
        for expected_hr in [S_FALSE, E_FAIL, E_NOTIMPL] {
            let hr = update_tick(true, true, &given, &asked, &refusal, |_| expected_hr);
            assert_eq!(hr, expected_hr);
        }
        let mut calls = Vec::new();
        assert_eq!(
            update_tick(true, true, &given, &asked, &refusal, |d| {
                calls.push(d.map(|x| x.mode));
                S_OK
            }),
            S_OK
        );
        assert!(calls.is_empty());
        let expected_status = format!("Not available: {}", enable_refusal_reason(E_NOTIMPL));
        assert_eq!(status_for(true, Some(Ok(())), false, given.load(Relaxed), &refusal), expected_status);
        assert_eq!(status_for(false, Some(Ok(())), false, given.load(Relaxed), &refusal), "");
    }

    #[test]
    fn toggling_off_and_on_resets_enable_refusal_cap() {
        let wanted = AtomicBool::new(false);
        let given = AtomicU32::new(NONE);
        let asked = AtomicBool::new(false);
        let refusal = Mutex::new(RefusalState::default());
        set_wanted(true, &wanted, &refusal);
        for _ in 0..MAX_ENABLE_REFUSALS {
            assert_eq!(update_tick(true, true, &given, &asked, &refusal, |_| E_FAIL), E_FAIL);
        }
        set_wanted(false, &wanted, &refusal);
        set_wanted(true, &wanted, &refusal);
        let mut calls = Vec::new();
        assert_eq!(
            update_tick(true, true, &given, &asked, &refusal, |d| {
                calls.push(d.map(|x| x.mode));
                S_OK
            }),
            S_OK
        );
        assert_eq!(calls, [Some(MODE_ON), None]);
        assert_eq!(given.load(Relaxed), MODE_ON);
    }

    #[test]
    fn markers_are_the_sdk_bitfields() {
        assert_eq!(SIGNAL_FG_FRAME_TYPE, 4);
        assert_eq!(IS_INTERPOLATED_FRAME, 8);
        assert_eq!(SIGNAL_END_OF_FRAME, 32);
        let data = ApiDataV2::marker(SIGNAL_END_OF_FRAME);
        assert_eq!(data.version, 2);
        assert_eq!(data.flags, SIGNAL_END_OF_FRAME);
    }

    #[test]
    fn anti_lag_starts_off_is_asked_and_yields_to_framegen() {
        assert!(!wanted());
        set(true);
        assert!(wanted());
        set(false);
        assert!(!wanted());
        assert!(!should_run(false, false));
        assert!(!should_run(false, true));
        assert!(should_run(true, false));
        assert!(!should_run(true, true));
    }
}
