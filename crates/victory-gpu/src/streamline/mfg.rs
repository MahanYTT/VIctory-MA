//! MFG Unlocker can enter through the launcher, the mods folder, or a proxy loaded by Windows.
//! A mapped DLL is not enough to identify the unlocker or tell whether its backend owns the session.

use std::fmt::Display;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::{Acquire, Release}};
use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleExW, GetProcAddress};

use super::{Library, wide};

static ACTIVE: AtomicBool = AtomicBool::new(false);

// Integrated proxy names used by this title and the older split cores from the mod's install guard.
const MODULES: &[&str] = &[
    "MFGUnlocker.dll", "dxgi.dll", "winmm.dll", "version.dll", "d3d12.dll", "dinput8.dll",
    "winhttp.dll", "xinput1_4.dll", "RTXMFGCore.dll", "RTX40MFGCore.dll", "RTX30MFGCore.dll",
    "RTX30FGCore.dll", "RTX30FG3xCore.dll",
];

/// MFG Unlocker v1.7.2's version-1 status ABI (`source/native/single_module_status.h`).
/// It accepts the 64-byte layout and returns the backend ownership and duplicate status there.
#[repr(C)]
#[derive(Default)]
struct Status {
    size: u32,
    version: u32,
    backend_owner: u32,
    duplicate_suppressed: u32,
    _overlay_status: [u64; 6],
}

const _: () = assert!(size_of::<Status>() == 64);

impl Status {
    fn active(&self) -> bool {
        self.version == 1 && self.backend_owner != 0 && self.duplicate_suppressed == 0
    }
}

/// Whether the unlocker has an active backend in the current process.
pub fn loaded() -> bool {
    ACTIVE.load(Acquire) || MODULES.iter().any(|name| {
        let wide_name = wide(Path::new(name));
        let mut module = std::ptr::null_mut();
        // SAFETY: a terminated module name and an out pointer. `Library` holds this reference
        // through the export lookup and status call. This never loads a DLL from disk.
        if unsafe { GetModuleHandleExW(0, wide_name.as_ptr(), &mut module) } == 0 || module.is_null() {
            return false;
        }
        let library = Library(module);
        observe(library.0, name)
    })
}

/// Checks the unlocker's exports while the caller keeps the module loaded.
pub(super) fn observe(module: HMODULE, dll: impl Display) -> bool {
    if module.is_null() {
        return false;
    }
    // SAFETY: the caller keeps `module` loaded (checked non-null) and the export names are NUL-terminated.
    let active = unsafe {
        if let Some(query) = GetProcAddress(module, c"MfgUnlockSingleModuleQuery".as_ptr().cast()) {
            let query: unsafe extern "system" fn(*mut Status) -> i32 = std::mem::transmute(query);
            let mut status = Status { size: size_of::<Status>() as u32, ..Status::default() };
            let active = query(&mut status) != 0 && status.active();
            if !active {
                tracing::warn!(%dll, backend_owner = status.backend_owner, duplicate_suppressed = status.duplicate_suppressed,
                    "MFG Unlocker DLL is loaded but its backend is inactive");
            }
            active
        } else {
            GetProcAddress(module, c"MfgUnlockCoreLoaded".as_ptr().cast()).is_some()
        }
    };
    if active && !ACTIVE.swap(true, Release) {
        tracing::info!(%dll, "MFG Unlocker backend detected before Streamline initialization");
    }
    active
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mfg_status_requires_the_backend_owner() {
        let mut status = Status { size: 64, version: 1, backend_owner: 1, ..Status::default() };
        assert!(status.active());
        status.duplicate_suppressed = 1;
        assert!(!status.active());
        status.duplicate_suppressed = 0;
        status.backend_owner = 0;
        assert!(!status.active());
        status.backend_owner = 1;
        status.version = 0;
        assert!(!status.active());
    }

    #[test]
    fn observe_rejects_null_module() {
        assert!(!observe(std::ptr::null_mut(), "null.dll"));
    }
}
