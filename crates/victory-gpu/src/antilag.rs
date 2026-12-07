//! AMD Radeon Anti-Lag 2 (`VICTORY_ANTILAG2=1`; off by default): asks the AMD
//! driver (`amdxc64.dll`, `AmdExtD3DCreateInterface`) to pace each frame's
//! game tick right before the title reads input (`crate::reflex::tick_begin`).
//!
//! - Off by default: nothing is looked for, loaded or called until
//!   `VICTORY_ANTILAG2=1` is active at startup or toggled live ([`set_enabled`]).
//!   Turning it off sends `MODE_OFF` on the next game tick once, and then
//!   stops touching the driver.
//! - Automatically yields while frame generation is active
//!   (`crate::dlssfg::running().is_some() || crate::slfg::live()`): sends
//!   `MODE_OFF` once when generation starts and `MODE_ON` again when it stops.
//! - Uses `GetModuleHandleA("amdxc64.dll")` (never `LoadLibrary`), so it is a
//!   silent no-op, logged once, when the AMD D3D12 driver is not loaded in the
//!   process or does not export `AmdExtD3DCreateInterface`.

#[cfg(windows)]
use std::ffi::c_void;
use std::sync::OnceLock;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
#[cfg(windows)]
use std::sync::{Mutex, PoisonError};

#[cfg(windows)]
use windows::Win32::Graphics::Direct3D12::ID3D12Device;
#[cfg(windows)]
use windows::core::{GUID, HRESULT, Interface};

/// `IAmdExtAntiLagApi` (`44085fbe-e839-40c5-bf38-0ebc5ab4d0a6`).
#[cfg(windows)]
const IID_ANTI_LAG: GUID = GUID::from_u128(0x44085fbe_e839_40c5_bf38_0ebc5ab4d0a6);

/// SDK `APIData_v1`: 32 bytes.
#[cfg(windows)]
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
#[cfg(windows)]
const _: () = assert!(std::mem::size_of::<ApiDataV1>() == 32);

/// The SDK's modes (`ffx_antilag2_dx12.h`: 0 quiet, 1 on, 2 off).
#[cfg(windows)]
const MODE_ON: u32 = 1;
#[cfg(windows)]
const MODE_OFF: u32 = 2;

#[cfg(windows)]
impl ApiDataV1 {
    fn mode(mode: u32) -> ApiDataV1 {
        ApiDataV1 {
            size: 32,
            version: 1,
            mode,
            control: std::ptr::null(),
            control_len: 0,
            max_fps: 0,
        }
    }
}

/// `IUnknown` + `Update`.
#[cfg(windows)]
#[repr(C)]
struct Vtbl {
    _query: usize,
    _add_ref: usize,
    release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    update: unsafe extern "system" fn(this: *mut c_void, data: *mut c_void) -> HRESULT,
}

#[cfg(windows)]
struct Api(*mut c_void);
// SAFETY: driver interface is invoked serially under `GIVING` on game ticks / shutdown.
#[cfg(windows)]
unsafe impl Send for Api {}
// SAFETY: shared through `OnceLock`; every `update` call is serialized by `GIVING`.
#[cfg(windows)]
unsafe impl Sync for Api {}

#[cfg(windows)]
impl Api {
    /// The SDK's `Update`: the mode (and no frame cap), once per frame.
    fn update(&self, mode: u32) -> HRESULT {
        let mut data = ApiDataV1::mode(mode);
        // SAFETY: live interface returned by `AmdExtD3DCreateInterface`; first word is its vtable;
        // `data` lives through the call.
        unsafe {
            let vtbl = *(self.0 as *const *const Vtbl);
            ((*vtbl).update)(self.0, (&raw mut data).cast())
        }
    }
}

#[cfg(windows)]
impl Drop for Api {
    fn drop(&mut self) {
        // SAFETY: `Api` owns the reference `AmdExtD3DCreateInterface` handed out.
        unsafe {
            let vtbl = *(self.0 as *const *const Vtbl);
            ((*vtbl).release)(self.0);
        }
    }
}

const STATE_UNSET: u8 = 0;
const STATE_OFF: u8 = 1;
const STATE_ON: u8 = 2;

/// Live state override from [`set_enabled`] (`0`: read `VICTORY_ANTILAG2`, `1`: off, `2`: on).
static WANTED: AtomicU8 = AtomicU8::new(STATE_UNSET);
/// The mode last given to the driver ([`MODE_ON`] or [`MODE_OFF`]),
/// [`NONE`] before the first tick that gave one.
#[cfg(windows)]
static GIVEN: AtomicU32 = AtomicU32::new(NONE);
/// Whether Anti-Lag 2 was requested at the last driver update, separating manual
/// toggles from automatic frame-generation yields in logs.
#[cfg(windows)]
static ASKED: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
const NONE: u32 = u32::MAX;
/// Serializes driver extension calls (the SDK's calls must not overlap).
#[cfg(windows)]
static GIVING: Mutex<()> = Mutex::new(());

fn env_enabled() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    *ENV.get_or_init(|| {
        std::env::var("VICTORY_ANTILAG2")
            .or_else(|_| std::env::var("VICTORY_ANTILAG2"))
            .is_ok_and(|v| v.trim() == "1")
    })
}

/// Whether Anti-Lag 2 is currently active in the driver (`MODE_ON`).
pub(crate) fn active() -> bool {
    #[cfg(windows)]
    {
        GIVEN.load(Relaxed) == MODE_ON
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Asks for Anti-Lag 2 (`on`) or turns it off live from any thread (takes effect
/// on the next game tick).
pub fn set_enabled(on: bool) {
    WANTED.store(if on { STATE_ON } else { STATE_OFF }, Relaxed);
}

/// Whether Anti-Lag 2 is currently enabled ([`set_enabled`] override or `VICTORY_ANTILAG2=1`).
pub fn enabled() -> bool {
    match WANTED.load(Relaxed) {
        STATE_ON => true,
        STATE_OFF => false,
        _ => env_enabled(),
    }
}

#[cfg(any(windows, test))]
pub(crate) fn should_run(wanted: bool, fg_enabled: bool) -> bool {
    wanted && !fg_enabled
}

#[cfg(windows)]
fn fg_enabled() -> bool {
    crate::dlssfg::running().is_some() || crate::slfg::live()
}

/// The driver's interface, or why there is none; created lazily on the first tick
/// that asks for it while `enabled()` is true.
#[cfg(windows)]
static API: OnceLock<Result<Api, String>> = OnceLock::new();

#[cfg(windows)]
fn api(make: bool) -> Option<&'static Api> {
    let loaded = if make {
        API.get_or_init(|| {
            let made = crate::host::host()
                .map(|h| h.device.clone())
                .ok_or_else(|| "no host device".to_owned())
                .and_then(|device| create(&device));
            match &made {
                Ok(_) => tracing::info!("Anti-Lag 2 active"),
                Err(why) => tracing::info!("Anti-Lag 2 requested but unavailable: {why}"),
            }
            made
        })
    } else {
        API.get()?
    };
    loaded.as_ref().ok()
}

#[cfg(windows)]
fn create(device: &ID3D12Device) -> Result<Api, String> {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    use windows::core::s;
    type Create = unsafe extern "system" fn(
        outer: *mut c_void,
        riid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT;
    // SAFETY: queries already-loaded AMD D3D12 user-mode driver DLL without loading any new DLL.
    let module = unsafe { GetModuleHandleA(s!("amdxc64.dll")) }
        .map_err(|_| "amdxc64.dll not loaded".to_owned())?;
    // SAFETY: resolves documented AMD extension factory export.
    let proc = unsafe { GetProcAddress(module, s!("AmdExtD3DCreateInterface")) }
        .ok_or_else(|| "driver does not export AmdExtD3DCreateInterface".to_owned())?;
    // SAFETY: matches AMD Anti-Lag 2 SDK factory signature.
    let create_fn: Create = unsafe { std::mem::transmute(proc) };
    let mut out = std::ptr::null_mut();
    // SAFETY: host D3D12 device passed as outer IUnknown; `out` is local stack storage.
    let hr = unsafe { create_fn(device.as_raw(), &IID_ANTI_LAG, &mut out) };
    if hr.is_err() || out.is_null() {
        return Err(format!("driver returned no IAmdExtAntiLagApi ({hr:?})"));
    }
    let api = Api(out);
    let hr = api.update(MODE_ON);
    if hr.is_err() {
        return Err(format!("driver refused Anti-Lag 2 initialization ({hr:?})"));
    }
    Ok(api)
}

/// Called once per game tick right before the title samples input
/// (`crate::reflex::tick_begin`).
#[cfg(windows)]
pub(crate) fn tick_start() {
    let wanted = enabled();
    // Fast path when off and never given `MODE_ON`.
    if !wanted && GIVEN.load(Relaxed) != MODE_ON {
        return;
    }
    let run = should_run(wanted, fg_enabled());
    let mode = if run { MODE_ON } else { MODE_OFF };
    let _one = GIVING.lock().unwrap_or_else(PoisonError::into_inner);
    let given = GIVEN.load(Relaxed);
    if !run && given != MODE_ON {
        return;
    }
    let fresh = run && API.get().is_none();
    let Some(api) = api(run) else {
        return;
    };
    // A freshly created interface already received `MODE_ON` inside `create()`.
    let hr = if fresh { HRESULT(0) } else { api.update(mode) };
    if hr.is_err() {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(?hr, run, "Anti-Lag 2: the driver refused a tick's update (said once)");
        });
    } else if given != NONE && run != (given == MODE_ON) {
        if wanted != ASKED.load(Relaxed) {
            tracing::info!("Anti-Lag 2 {}", if run { "on" } else { "off" });
        } else {
            tracing::info!(
                "Anti-Lag 2: frame generation {}",
                if run { "stopped, on again" } else { "started, off" }
            );
        }
    }
    ASKED.store(wanted, Relaxed);
    GIVEN.store(mode, Relaxed);
}

#[cfg(not(windows))]
pub(crate) fn tick_start() {}

/// Tells the driver `MODE_OFF` on shutdown if Anti-Lag 2 was left active.
#[cfg(windows)]
pub fn shutdown() {
    if GIVEN.load(Relaxed) != MODE_ON {
        return;
    }
    let _one = GIVING.lock().unwrap_or_else(PoisonError::into_inner);
    if GIVEN.load(Relaxed) != MODE_ON {
        return;
    }
    if let Some(Ok(api)) = API.get() {
        let _ = api.update(MODE_OFF);
    }
    GIVEN.store(MODE_OFF, Relaxed);
}

#[cfg(not(windows))]
pub fn shutdown() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antilag2_starts_off_is_asked_and_yields_to_framegen() {
        let prev = WANTED.swap(STATE_UNSET, Relaxed);
        assert!(!enabled());
        set_enabled(true);
        assert!(enabled());
        set_enabled(false);
        assert!(!enabled());
        WANTED.store(prev, Relaxed);

        assert!(!should_run(false, false));
        assert!(!should_run(false, true));
        assert!(should_run(true, false));
        assert!(!should_run(true, true));
    }
}
