//! The display and what the system shell does for a title: HDR mode, screen
//! timeout deferrals, launching URIs, screenshots.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{c_char, c_void};

use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, NOT_SUPPORTED, Object, S_OK, add_ref, missing, put, text,
};

/// HDR mode; asked for with this interface id since 2020.
pub const HDR_PROVIDER: Guid = Guid::new(
    0x03f0_fe74,
    0xfdd9,
    0x4e5c,
    [0xb6, 0x30, 0xf9, 0x33, 0x9c, 0x47, 0xac, 0xc5],
);
pub const HDR_IID: Guid = Guid::new(
    0x35f0_7670,
    0x706e,
    0x4bfb,
    [0x94, 0x76, 0x09, 0x07, 0x98, 0xc5, 0xeb, 0xf3],
);
/// Launching URIs and screen timeout deferrals; the interface id is the
/// provider's.
pub const SHELL: Guid = Guid::new(
    0x1b33_9674,
    0x328d,
    0x4283,
    [0xa2, 0x00, 0x31, 0x71, 0xf1, 0x8d, 0x36, 0x39],
);
/// Screenshots and clips.
pub const CAPTURE_PROVIDER: Guid = Guid::new(
    0xa4f1_aee2,
    0x4bf1,
    0x4485,
    [0xb0, 0x08, 0xa7, 0xc2, 0x6d, 0x52, 0xac, 0x27],
);
/// As the title (2026) asks for it; it calls 0x28 (take a
/// screenshot) with the public API's arguments.
pub const CAPTURE_IID_2026: Guid = Guid::new(
    0x22e6_72d7,
    0xb4e3,
    0x406c,
    [0xbd, 0x50, 0x8f, 0x0d, 0x25, 0x23, 0x6f, 0x9e],
);

pub static HDR_OBJECT: Object = Object::new("hdr", &HDR_VTABLE);
pub static SHELL_OBJECT: Object = Object::new("shell", &SHELL_VTABLE);
pub static CAPTURE_OBJECT: Object = Object::new("capture", &CAPTURE_VTABLE);

pub const INTERFACES: &[Interface] = &[
    (HDR_PROVIDER, HDR_IID, &HDR_OBJECT),
    (SHELL, SHELL, &SHELL_OBJECT),
    (CAPTURE_PROVIDER, CAPTURE_IID_2026, &CAPTURE_OBJECT),
];

type This = *const Object;

/// 1: enabled (HDR10 when `VICTORY_HDR=1` and the display is in HDR), 2: disabled (SDR).
extern "system" fn try_enable_hdr(_: This, preference: u32, info: *mut c_void) -> u32 {
    if let Some([min, max, max_full]) = victory_gpu::hdr::display_info() {
        if !info.is_null() {
            // XDisplayHdrModeInfo: { f32 minToneMapLuminance, maxToneMapLuminance, maxFullFrameToneMapLuminance }
            // SAFETY: title-provided out struct of 3 f32s.
            unsafe {
                let out = info.cast::<[f32; 3]>();
                out.write([min, max, max_full]);
            }
        }
        tracing::info!(preference, min, max, max_full, "HDR mode: enabled (HDR10)");
        return 1;
    }
    tracing::debug!(preference, "HDR mode: disabled (SDR presentation)");
    if !info.is_null() {
        // An SDR display's range, chosen rather than measured: 0 to 100 nits
        // (zeros would leave a title's tone mapping dividing by zero).
        // SAFETY: title-provided out struct of 3 f32s.
        unsafe {
            let out = info.cast::<[f32; 3]>();
            out.write([0.0f32, 100.0, 100.0]);
        }
    }
    2
}

/// Nothing launches URIs for the title: no store, browser or console app
/// exists here, and the console's are online services.
extern "system" fn launch_uri(_: This, _user: *const c_void, uri: *const c_char) -> HRESULT {
    tracing::debug!(uri = text(uri).unwrap_or_default(), "URI: not launched");
    NOT_SUPPORTED
}

/// A deferral keeps the host display on, as on the console, through a
/// power request; the handle is that request.
extern "system" fn acquire_deferral(_: This, out: *mut *mut c_void) -> HRESULT {
    use windows_sys::Win32::System::Power::{
        PowerCreateRequest, PowerRequestDisplayRequired, PowerSetRequest,
    };
    use windows_sys::Win32::System::Threading::{
        POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT,
    };
    if out.is_null() {
        return super::xasync::E_INVALIDARG;
    }
    let mut reason: Vec<u16> = "Title display deferral\0".encode_utf16().collect();
    let mut context = REASON_CONTEXT {
        Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        ..Default::default()
    };
    context.Reason.SimpleReasonString = reason.as_mut_ptr();
    // SAFETY: a valid context; the string is copied by the call.
    let request = unsafe { PowerCreateRequest(&context) };
    if request as isize == -1 {
        return last_error();
    }
    // SAFETY: the request we just created.
    if unsafe { PowerSetRequest(request, PowerRequestDisplayRequired) } == 0 {
        let hr = last_error();
        // SAFETY: as above; not handed out.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(request) };
        return hr;
    }
    put(out, request)
}

extern "system" fn close_deferral(_: This, handle: *mut c_void) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Power::{PowerClearRequest, PowerRequestDisplayRequired};
    if !handle.is_null() {
        // SAFETY: a request from `acquire_deferral`.
        unsafe {
            PowerClearRequest(handle, PowerRequestDisplayRequired);
            CloseHandle(handle);
        }
    }
}

fn last_error() -> HRESULT {
    // SAFETY: no preconditions.
    let code = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    (0x8007_0000 | (code & 0xffff)) as i32
}

/// `XAppCaptureTakeScreenshotResult` (XAppCapture.h, 2610): the shot's
/// local id, then the formats it is kept in.
#[repr(C)]
pub struct ScreenshotResult {
    pub local_id: [u8; 250],
    pub formats: u16,
}

/// `XAppCaptureScreenshotFormatFlag::SDR`.
const SDR: u16 = 1;

/// `XAppCaptureTakeScreenshot(user, result)`: the next frame shown, saved as
/// `photo-<seconds>-<n>.png` in the title's screenshots folder (beside its
/// saves; `victory_gpu::screenshot`). The local id is the file's name, the
/// format SDR.
extern "system" fn take_screenshot(
    _: This,
    _user: *const c_void,
    result: *mut ScreenshotResult,
) -> HRESULT {
    use std::sync::atomic::{AtomicU32, Ordering};
    static TAKEN: AtomicU32 = AtomicU32::new(0);
    if result.is_null() {
        return super::xasync::E_INVALIDARG;
    }
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let name = format!(
        "photo-{seconds}-{}.png",
        TAKEN.fetch_add(1, Ordering::Relaxed)
    );
    let path = crate::runtime::title().screenshots().join(&name);
    tracing::info!(path = %path.display(), "screenshot asked for: the next frame shown");
    victory_gpu::screenshot::request(path);
    let mut out = ScreenshotResult {
        local_id: [0; 250],
        formats: SDR,
    };
    out.local_id[..name.len()].copy_from_slice(name.as_bytes());
    // SAFETY: checked non-null; the title passes room for the result.
    unsafe { result.write(out) };
    S_OK
}

static HDR_VTABLE: Methods<5> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),
    try_enable_hdr as *const (), // 0x20
]);

static SHELL_VTABLE: Methods<6> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    launch_uri as *const (),       // 0x18
    acquire_deferral as *const (), // 0x20
    close_deferral as *const (),   // 0x28
]);

static CAPTURE_VTABLE: Methods<6> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),    // 0x18 diagnostic screenshot
    missing::<4> as *const (),    // 0x20 diagnostic clip
    take_screenshot as *const (), // 0x28
]);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdr_info_is_written_for_sdr() {
        let mut info = [f32::NAN; 3];
        assert_eq!(
            try_enable_hdr(&HDR_OBJECT, 0, (&raw mut info).cast()),
            2,
            "disabled"
        );
        assert_eq!(info, [0.0, 100.0, 100.0]);
        assert_eq!(
            try_enable_hdr(&HDR_OBJECT, 1, std::ptr::null_mut()),
            2,
            "no info asked for"
        );
    }

    #[test]
    fn a_screenshot_is_asked_for_and_named() {
        assert_layout!(ScreenshotResult, 252, { local_id: 0, formats: 250 });
        let mut result = ScreenshotResult {
            local_id: [0xcc; 250],
            formats: 0,
        };
        assert_eq!(take_screenshot(&CAPTURE_OBJECT, std::ptr::null(), &mut result), S_OK);
        let id = std::ffi::CStr::from_bytes_until_nul(&result.local_id)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(id.starts_with("photo-") && id.ends_with(".png"), "{id}");
        assert_eq!(result.formats, SDR);
        assert_eq!(
            take_screenshot(&CAPTURE_OBJECT, std::ptr::null(), std::ptr::null_mut()),
            super::super::xasync::E_INVALIDARG
        );
    }
}
