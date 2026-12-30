//! Native 4-motor Xbox controller vibration (`LeftMotor`, `RightMotor`,
//! `LeftTrigger`, `RightTrigger`) via Windows' built-in WinRT
//! `Windows.Gaming.Input.Gamepad` API, loaded dynamically from `combase.dll`.
//!
//! Legacy `XInputSetState` only exposes the two body motors (`wLeftMotorSpeed`,
//! `wRightMotorSpeed`) and discards Xbox One / Xbox Series X|S Impulse Trigger
//! channels unless the user manually drops `SDL3.dll` beside `victory.exe`.
//! `Windows.Gaming.Input.Gamepad::put_Vibration` ships in every Windows 10 and
//! Windows 11 installation and sends all four motors in one atomic GIP packet
//! over USB, the Xbox Wireless Adapter, and Bluetooth — with zero external DLLs
//! and zero extra crate dependencies.
//!
//! Enabled by default on Windows (`VICTORY_XBOX_WGI=0` forces legacy 2-motor
//! XInput fallback). When WinRT activation is unavailable (e.g. Wine/Proton) or
//! no WGI gamepad is enumerated yet for a slot, callers fall back cleanly to
//! `XInputSetState`.

use std::sync::LazyLock;

fn parse_wgi_enabled(raw: Option<&str>) -> bool {
    let Some(val) = raw.map(str::trim) else {
        return true;
    };
    if val.is_empty() {
        return true;
    }
    !(val == "0"
        || val.eq_ignore_ascii_case("off")
        || val.eq_ignore_ascii_case("false")
        || val.eq_ignore_ascii_case("no"))
}

/// Whether native 4-motor `Windows.Gaming.Input` vibration is enabled
/// (`VICTORY_XBOX_WGI`, default on on Windows; `0`/`off` disables).
pub(super) fn enabled() -> bool {
    #[cfg(windows)]
    {
        static ON: LazyLock<bool> = LazyLock::new(|| {
            parse_wgi_enabled(std::env::var("VICTORY_XBOX_WGI").ok().as_deref())
        });
        *ON
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Maps a sparse XInput slot (`0..4`) to a dense `Windows.Gaming.Input`
/// `Gamepads` index by counting connected XInput slots ahead of it.
pub(super) fn dense_slot_index(slot: usize, connected: &[bool]) -> Option<usize> {
    if slot >= connected.len() || !connected[slot] {
        return None;
    }
    Some(connected[..slot].iter().filter(|&&on| on).count())
}

/// Converts 16-bit motor duty cycles `(low, high, left_trigger, right_trigger)`
/// to normalized `0.0..=1.0` `f64` values for `GamepadVibration`.
#[cfg(any(windows, test))]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct GamepadVibration {
    pub left_motor: f64,
    pub right_motor: f64,
    pub left_trigger: f64,
    pub right_trigger: f64,
}

#[cfg(any(windows, test))]
impl GamepadVibration {
    pub(super) const ZERO: Self = Self {
        left_motor: 0.0,
        right_motor: 0.0,
        left_trigger: 0.0,
        right_trigger: 0.0,
    };

    pub(super) fn from_u16(low: u16, high: u16, left_trigger: u16, right_trigger: u16) -> Self {
        let scale = |v: u16| f64::from(v) / f64::from(u16::MAX);
        Self {
            left_motor: scale(low),
            right_motor: scale(high),
            left_trigger: scale(left_trigger),
            right_trigger: scale(right_trigger),
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::ptr;

    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    use super::GamepadVibration;

    type Hresult = i32;
    type RoInitializeFn = unsafe extern "system" fn(u32) -> Hresult;
    type RoGetActivationFactoryFn =
        unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> Hresult;
    type WindowsCreateStringReferenceFn =
        unsafe extern "system" fn(*const u16, u32, *mut HstringHeader, *mut *mut c_void) -> Hresult;

    const RO_INIT_MULTITHREADED: u32 = 1;
    const RPC_E_CHANGED_MODE: Hresult = 0x8001_0106_u32 as i32;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    /// `IID_IGamepadStatics` (`8bbce529-d49c-39e9-9560-e47dde96b7c8`,
    /// verified against Windows SDK `windows.gaming.input.h`).
    const IID_IGAMEPAD_STATICS: Guid = Guid {
        data1: 0x8bbc_e529,
        data2: 0xd49c,
        data3: 0x39e9,
        data4: [0x95, 0x60, 0xe4, 0x7d, 0xde, 0x96, 0xb7, 0xc8],
    };

    /// `HSTRING_HEADER` on 64-bit Windows (`hstring.h`: 24 bytes, 8-byte aligned).
    #[repr(C, align(8))]
    struct HstringHeader([u8; 24]);

    const _: () = assert!(std::mem::size_of::<HstringHeader>() == 24);
    const _: () = assert!(std::mem::size_of::<GamepadVibration>() == 32);

    /// UTF-16 `Windows.Gaming.Input.Gamepad\0` (28 code units excluding NUL).
    const GAMEPAD_CLASS_WIDE: &[u16] = &[
        b'W' as u16, b'i' as u16, b'n' as u16, b'd' as u16, b'o' as u16, b'w' as u16,
        b's' as u16, b'.' as u16, b'G' as u16, b'a' as u16, b'm' as u16, b'i' as u16,
        b'n' as u16, b'g' as u16, b'.' as u16, b'I' as u16, b'n' as u16, b'p' as u16,
        b'u' as u16, b't' as u16, b'.' as u16, b'G' as u16, b'a' as u16, b'm' as u16,
        b'e' as u16, b'p' as u16, b'a' as u16, b'd' as u16, 0,
    ];

    const COMBASE_WIDE: &[u16] = &[
        b'c' as u16, b'o' as u16, b'm' as u16, b'b' as u16, b'a' as u16, b's' as u16,
        b'e' as u16, b'.' as u16, b'd' as u16, b'l' as u16, b'l' as u16, 0,
    ];

    /// Minimal COM pointer wrapper ensuring every WinRT interface is released.
    struct ComPtr(*mut c_void);

    // SAFETY: `Windows.Gaming.Input.Gamepad` and its activation factory are
    // agile (`MarshalingType.Agile`, MTA-safe across threads).
    unsafe impl Send for ComPtr {}

    impl ComPtr {
        #[inline]
        fn as_ptr(&self) -> *mut c_void {
            self.0
        }

        /// Reads vtable slot `index` from a live COM interface pointer.
        ///
        /// # Safety
        /// `self.0` must be a valid COM interface whose vtable has at least `index + 1` entries.
        #[inline]
        unsafe fn vtable_slot(&self, index: usize) -> *const c_void {
            // SAFETY: caller guarantees valid COM interface layout and vtable bounds.
            unsafe {
                let vtbl = *(self.0 as *const *const *const c_void);
                *vtbl.add(index)
            }
        }
    }

    impl Drop for ComPtr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: slot 2 of every COM/WinRT interface is `IUnknown::Release`.
                unsafe {
                    let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                        std::mem::transmute(self.vtable_slot(2));
                    release(self.0);
                }
                self.0 = ptr::null_mut();
            }
        }
    }

    /// Thread-owned handle to `Windows.Gaming.Input.IGamepadStatics`.
    /// Activated once on the rumble thread so WGI's background device watcher
    /// finishes enumerating before gameplay starts.
    pub(in super::super) struct WgiRumble {
        statics: Option<ComPtr>,
        logged_ready: bool,
    }

    impl WgiRumble {
        pub(in super::super) fn new() -> Self {
            if !super::enabled() {
                return Self {
                    statics: None,
                    logged_ready: false,
                };
            }
            let statics = activate_statics();
            if statics.is_some() {
                tracing::debug!(
                    "xbox haptics: Windows.Gaming.Input 4-motor impulse trigger backend ready"
                );
            }
            Self {
                statics,
                logged_ready: false,
            }
        }

        /// Returns the currently enumerated `Windows.Gaming.Input.Gamepad` count.
        #[cfg(test)]
        pub(super) fn gamepad_count(&self) -> Option<u32> {
            let view = self.gamepads_view()?;
            get_view_size(&view)
        }

        /// Sends all 4 motors to the WGI gamepad corresponding to `dense_index`.
        /// Returns `true` when WGI accepted the 4-motor command, or `false` if
        /// the caller should fall back to `XInputSetState`.
        pub(in super::super) fn set(&mut self, dense_index: usize, vib: GamepadVibration) -> bool {
            let Some(view) = self.gamepads_view() else {
                return false;
            };
            let Some(count) = get_view_size(&view) else {
                return false;
            };
            if dense_index >= count as usize {
                return false;
            }
            let Some(pad) = get_view_at(&view, dense_index as u32) else {
                return false;
            };
            if put_vibration(&pad, vib) {
                if !self.logged_ready {
                    self.logged_ready = true;
                    tracing::info!(
                        pads = count,
                        "xbox haptics: driving 4-motor body + impulse triggers via Windows.Gaming.Input"
                    );
                }
                true
            } else {
                false
            }
        }

        /// Zeroes all 4 motors on every currently enumerated WGI gamepad.
        pub(super) fn stop_all(&self) {
            let Some(view) = self.gamepads_view() else {
                return;
            };
            let Some(count) = get_view_size(&view) else {
                return;
            };
            for i in 0..count {
                if let Some(pad) = get_view_at(&view, i) {
                    let _ = put_vibration(&pad, GamepadVibration::ZERO);
                }
            }
        }

        fn gamepads_view(&self) -> Option<ComPtr> {
            let statics = self.statics.as_ref()?;
            let mut view: *mut c_void = ptr::null_mut();
            // SAFETY: `IGamepadStatics::get_Gamepads` is vtable slot 10
            // (after 6 `IInspectable` + 4 event registration methods).
            let hr = unsafe {
                let get_gamepads: unsafe extern "system" fn(
                    *mut c_void,
                    *mut *mut c_void,
                ) -> Hresult = std::mem::transmute(statics.vtable_slot(10));
                get_gamepads(statics.as_ptr(), &mut view)
            };
            (hr >= 0 && !view.is_null()).then_some(ComPtr(view))
        }
    }

    /// Best-effort immediate 4-motor stop across all WGI gamepads on shutdown.
    pub(in super::super) fn stop_all_now() {
        if !super::enabled() {
            return;
        }
        let wgi = WgiRumble::new();
        wgi.stop_all();
    }

    fn get_view_size(view: &ComPtr) -> Option<u32> {
        let mut size: u32 = 0;
        // SAFETY: `IVectorView<Gamepad>::get_Size` is vtable slot 7
        // (after 6 `IInspectable` + slot 6 `GetAt`).
        let hr = unsafe {
            let get_size: unsafe extern "system" fn(*mut c_void, *mut u32) -> Hresult =
                std::mem::transmute(view.vtable_slot(7));
            get_size(view.as_ptr(), &mut size)
        };
        (hr >= 0).then_some(size)
    }

    fn get_view_at(view: &ComPtr, index: u32) -> Option<ComPtr> {
        let mut pad: *mut c_void = ptr::null_mut();
        // SAFETY: `IVectorView<Gamepad>::GetAt` is vtable slot 6.
        let hr = unsafe {
            let get_at: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> Hresult =
                std::mem::transmute(view.vtable_slot(6));
            get_at(view.as_ptr(), index, &mut pad)
        };
        (hr >= 0 && !pad.is_null()).then_some(ComPtr(pad))
    }

    fn put_vibration(pad: &ComPtr, vib: GamepadVibration) -> bool {
        // SAFETY: `IGamepad::put_Vibration` is vtable slot 7
        // (after 6 `IInspectable` + slot 6 `get_Vibration`). On x86-64 Windows,
        // `#[repr(C)] GamepadVibration` (32 bytes) matches the MSVC ABI for
        // `ABI::Windows::Gaming::Input::GamepadVibration` passed by value.
        let hr = unsafe {
            let put: unsafe extern "system" fn(*mut c_void, GamepadVibration) -> Hresult =
                std::mem::transmute(pad.vtable_slot(7));
            put(pad.as_ptr(), vib)
        };
        hr >= 0
    }

    fn activate_statics() -> Option<ComPtr> {
        // SAFETY: `COMBASE_WIDE` is a NUL-terminated static UTF-16 DLL name.
        let combase = unsafe { LoadLibraryW(COMBASE_WIDE.as_ptr()) };
        if combase.is_null() {
            return None;
        }
        // SAFETY: `combase` is a live module handle; export names are NUL-terminated ASCII.
        let ro_init = unsafe { GetProcAddress(combase, b"RoInitialize\0".as_ptr()) }?;
        // SAFETY: as above.
        let ro_factory = unsafe { GetProcAddress(combase, b"RoGetActivationFactory\0".as_ptr()) }?;
        // SAFETY: as above.
        let win_str_ref =
            unsafe { GetProcAddress(combase, b"WindowsCreateStringReference\0".as_ptr()) }?;

        // SAFETY: resolved `combase.dll` exports with documented WinRT signatures.
        let ro_init: RoInitializeFn = unsafe { std::mem::transmute(ro_init) };
        // SAFETY: as above.
        let ro_factory: RoGetActivationFactoryFn = unsafe { std::mem::transmute(ro_factory) };
        // SAFETY: as above.
        let win_str_ref: WindowsCreateStringReferenceFn =
            unsafe { std::mem::transmute(win_str_ref) };

        // SAFETY: initializes WinRT MTA on the calling thread; `RPC_E_CHANGED_MODE`
        // means COM/WinRT is already initialized in STA, which is also valid.
        let hr = unsafe { ro_init(RO_INIT_MULTITHREADED) };
        if hr < 0 && hr != RPC_E_CHANGED_MODE {
            tracing::debug!(hr = format_args!("{hr:#010x}"), "xbox haptics: RoInitialize failed");
            return None;
        }

        let mut header = HstringHeader([0u8; 24]);
        let mut hstring: *mut c_void = ptr::null_mut();
        let len = (GAMEPAD_CLASS_WIDE.len() - 1) as u32;
        // SAFETY: `GAMEPAD_CLASS_WIDE` is NUL-terminated UTF-16 with length `len`;
        // `header` and `hstring` live through the `RoGetActivationFactory` call.
        let hr = unsafe { win_str_ref(GAMEPAD_CLASS_WIDE.as_ptr(), len, &mut header, &mut hstring) };
        if hr < 0 || hstring.is_null() {
            return None;
        }

        let mut factory: *mut c_void = ptr::null_mut();
        // SAFETY: valid fast-pass HSTRING and `IID_IGAMEPAD_STATICS`.
        let hr = unsafe { ro_factory(hstring, &IID_IGAMEPAD_STATICS, &mut factory) };
        if hr < 0 || factory.is_null() {
            tracing::debug!(
                hr = format_args!("{hr:#010x}"),
                "xbox haptics: Windows.Gaming.Input.Gamepad activation unavailable"
            );
            return None;
        }
        let statics = ComPtr(factory);
        // Kick off WGI's internal device watcher immediately by requesting the initial view.
        let mut view: *mut c_void = ptr::null_mut();
        // SAFETY: `IGamepadStatics::get_Gamepads` is vtable slot 10.
        let _ = unsafe {
            let get_gamepads: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hresult =
                std::mem::transmute(statics.vtable_slot(10));
            get_gamepads(statics.as_ptr(), &mut view)
        };
        if !view.is_null() {
            drop(ComPtr(view));
        }
        Some(statics)
    }
}

#[cfg(windows)]
pub(super) use imp::{WgiRumble, stop_all_now};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wgi_env_parser_defaults_on_and_honors_off_values() {
        assert!(parse_wgi_enabled(None));
        assert!(parse_wgi_enabled(Some("")));
        assert!(parse_wgi_enabled(Some("1")));
        assert!(parse_wgi_enabled(Some("on")));
        assert!(!parse_wgi_enabled(Some("0")));
        assert!(!parse_wgi_enabled(Some("0 ")));
        assert!(!parse_wgi_enabled(Some("off")));
        assert!(!parse_wgi_enabled(Some("FALSE")));
        assert!(!parse_wgi_enabled(Some("no")));
    }

    #[test]
    fn dense_slot_mapping_compacts_sparse_xinput_slots() {
        assert_eq!(dense_slot_index(0, &[false, true, false, true]), None);
        assert_eq!(dense_slot_index(1, &[false, true, false, true]), Some(0));
        assert_eq!(dense_slot_index(3, &[false, true, false, true]), Some(1));
        assert_eq!(dense_slot_index(2, &[true, true, true, false]), Some(2));
        assert_eq!(dense_slot_index(4, &[true; 4]), None);
    }

    #[test]
    fn vibration_scaling_normalizes_full_range() {
        assert_eq!(GamepadVibration::from_u16(0, 0, 0, 0), GamepadVibration::ZERO);
        let full = GamepadVibration::from_u16(u16::MAX, u16::MAX, u16::MAX, u16::MAX);
        assert_eq!(full.left_motor, 1.0);
        assert_eq!(full.right_motor, 1.0);
        assert_eq!(full.left_trigger, 1.0);
        assert_eq!(full.right_trigger, 1.0);
        let half = GamepadVibration::from_u16(32768, 16384, 49152, 0);
        assert!((half.left_motor - 0.5).abs() < 1e-4);
        assert!((half.right_motor - 0.25).abs() < 1e-4);
        assert!((half.left_trigger - 0.75).abs() < 1e-4);
        assert_eq!(half.right_trigger, 0.0);
    }

    #[cfg(windows)]
    #[test]
    fn wgi_activation_and_enumeration_succeed_cleanly() {
        let wgi = WgiRumble::new();
        // On Windows 10/11, activation and enumeration must succeed cleanly with 0 or more pads.
        let count = wgi.gamepad_count();
        assert!(count.is_some(), "Windows.Gaming.Input.Gamepad should enumerate cleanly on Windows");
    }
}
