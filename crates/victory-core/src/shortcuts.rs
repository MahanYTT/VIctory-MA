//! Windows accessibility shortcut guard (`VICTORY_STICKY_KEYS_GUARD`, default on).
//!
//! Pressing Shift five times (sprinting) triggers Windows' Sticky Keys prompt
//! over the game window and steals keyboard focus; holding Right Shift or Num
//! Lock similarly triggers Filter Keys and Toggle Keys. While the game window
//! is in the foreground, these hotkeys are temporarily disabled for the session
//! (never written to the registry) and restored on focus loss, normal exit, or
//! crash. Features that the user already has turned on are left untouched.
//!
//! If a prior run was terminated externally before restoring them, the next
//! foreground cycle detects that Windows' live flags differ from the user's
//! saved registry flags solely by the hotkey bits and restores the saved flags
//! when focus leaves.
//!
//! `VICTORY_STICKY_KEYS_GUARD=0` disables this guard.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError, TryLockError};
use std::time::Duration;

const SWITCH: &str = "VICTORY_STICKY_KEYS_GUARD";
/// `SKF_STICKYKEYSON`, `TKF_TOGGLEKEYSON`, `FKF_FILTERKEYSON`.
const IN_USE: u32 = 1;
/// `SKF_HOTKEYACTIVE | SKF_CONFIRMHOTKEY` (same bit positions for all three).
const SHORTCUT: u32 = 4 | 8;
/// Number of `u32` words in the largest struct (`FILTERKEYS`, 24 bytes).
const WORDS: usize = 6;

struct Feature {
    name: &'static str,
    read: u32,
    write: u32,
    bytes: u32,
    key: &'static str,
}

const FEATURES: [Feature; 3] = [
    Feature { name: "Sticky Keys", read: 0x3a, write: 0x3b, bytes: 8, key: "StickyKeys" },
    Feature { name: "Toggle Keys", read: 0x34, write: 0x35, bytes: 8, key: "ToggleKeys" },
    Feature { name: "Filter Keys", read: 0x32, write: 0x33, bytes: 24, key: "Keyboard Response" },
];

const RECHECK_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(4),
    Duration::from_secs(10),
];

type Settings = [u32; WORDS];
type Held = [[AtomicU32; WORDS]; FEATURES.len()];

static HELD: Held = [const { [const { AtomicU32::new(0) }; WORDS] }; FEATURES.len()];
static TURN: Mutex<()> = Mutex::new(());
static ENDED: AtomicBool = AtomicBool::new(false);
static TURNS: AtomicU64 = AtomicU64::new(0);

trait Keyboard {
    fn read(&self, feature: &Feature) -> Option<Settings>;
    fn saved(&self, feature: &Feature) -> Option<u32>;
    fn write(&self, feature: &Feature, settings: Settings) -> bool;
}

/// Call when the game window gains (`true`) or loses (`false`) foreground focus.
pub fn window_in_front(front: bool) {
    if !guarded() {
        return;
    }
    let (names, turn) = {
        let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
        (
            turned(&system::Windows, &HELD, front, &ENDED),
            TURNS.fetch_add(1, Ordering::Relaxed) + 1,
        )
    };
    if front {
        recheck_later(turn);
    }
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !names.is_empty() && !LOGGED.swap(true, Ordering::Relaxed) {
        tracing::info!(
            "keyboard: suppressed {} hotkeys while game window is focused ({SWITCH}=0 disables)",
            names.join(", ")
        );
    }
}

fn recheck_later(turn: u64) {
    let _ = std::thread::Builder::new()
        .name("victory-shortcuts".into())
        .spawn(move || {
            for wait in RECHECK_DELAYS {
                std::thread::sleep(wait);
                let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
                if TURNS.load(Ordering::Relaxed) != turn {
                    return;
                }
                turned(&system::Windows, &HELD, true, &ENDED);
            }
        });
}

/// Non-blocking restore for panic hooks; shortcuts can still be re-suppressed if caught.
pub fn put_back_now() {
    if let Some(_turn) = try_lock_turn(&TURN) {
        put_back(&system::Windows, &HELD);
    }
}

/// Non-blocking permanent restore on shutdown or crash.
pub fn put_back_for_good() {
    ENDED.store(true, Ordering::SeqCst);
    if let Some(_turn) = try_lock_turn(&TURN) {
        put_back(&system::Windows, &HELD);
    }
}

fn try_lock_turn(turn: &Mutex<()>) -> Option<MutexGuard<'_, ()>> {
    match turn.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(guard)) => Some(guard.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

fn guarded() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os(SWITCH).is_none() || crate::switch::on(SWITCH))
}

fn turned(keyboard: &impl Keyboard, held: &Held, front: bool, ended: &AtomicBool) -> Vec<&'static str> {
    let names = if front && !ended.load(Ordering::SeqCst) {
        set_aside(keyboard, held)
    } else {
        Vec::new()
    };
    if !front || ended.load(Ordering::SeqCst) {
        put_back(keyboard, held);
    }
    names
}

fn quiet(mut settings: Settings) -> Settings {
    settings[1] &= !SHORTCUT;
    settings
}

fn to_put_back(keyboard: &impl Keyboard, feature: &Feature) -> Option<Settings> {
    let mut found = keyboard.read(feature)?;
    if found[1] & SHORTCUT == 0 {
        found[1] = keyboard
            .saved(feature)
            .filter(|saved| saved & !SHORTCUT == found[1])?;
    }
    (found[1] & IN_USE == 0 && found[1] & SHORTCUT != 0).then_some(found)
}

fn set_aside(keyboard: &impl Keyboard, held: &Held) -> Vec<&'static str> {
    let mut names = Vec::new();
    for (feature, place) in FEATURES.iter().zip(held) {
        if place[0].load(Ordering::Acquire) != 0 {
            let kept: Settings = std::array::from_fn(|w| place[w].load(Ordering::Acquire));
            if keyboard.read(feature) == Some(kept) {
                keyboard.write(feature, quiet(kept));
            }
            continue;
        }
        let Some(found) = to_put_back(keyboard, feature) else {
            continue;
        };
        for (word, value) in place.iter().zip(found).rev() {
            word.store(value, Ordering::Release);
        }
        if keyboard.write(feature, quiet(found)) {
            names.push(feature.name);
        } else {
            place[0].store(0, Ordering::Release);
        }
    }
    names
}

fn put_back(keyboard: &impl Keyboard, held: &Held) -> Vec<&'static str> {
    let mut names = Vec::new();
    for (feature, place) in FEATURES.iter().zip(held) {
        let found: Settings = std::array::from_fn(|w| place[w].load(Ordering::Acquire));
        if found[0] == feature.bytes
            && keyboard.read(feature) == Some(quiet(found))
            && keyboard.write(feature, found)
        {
            names.push(feature.name);
        }
        place[0].store(0, Ordering::Release);
    }
    names
}

#[cfg(windows)]
mod system {
    use super::{Feature, Keyboard, Settings};
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::OnceLock;

    type Call = unsafe extern "system" fn(u32, u32, *mut c_void, u32) -> i32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(
            key: isize,
            path: *const u16,
            name: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut c_void,
            bytes: *mut u32,
        ) -> i32;
    }

    pub(super) struct Windows;

    fn system_parameters() -> Option<Call> {
        const SYSTEM32: u32 = 0x800;
        static CALL: OnceLock<Option<Call>> = OnceLock::new();
        *CALL.get_or_init(|| {
            let name: Vec<u16> = "user32.dll\0".encode_utf16().collect();
            // SAFETY: NUL-terminated UTF-16 DLL name and NUL-terminated ANSI export name; module stays loaded.
            let found = unsafe {
                let module = LoadLibraryExW(name.as_ptr(), null_mut(), SYSTEM32);
                if module.is_null() {
                    null_mut()
                } else {
                    GetProcAddress(module, c"SystemParametersInfoW".as_ptr().cast())
                }
            };
            // SAFETY: `SystemParametersInfoW` matches `Call`'s exact Windows ABI signature.
            (!found.is_null()).then(|| unsafe { std::mem::transmute::<*mut c_void, Call>(found) })
        })
    }

    impl Keyboard for Windows {
        fn read(&self, feature: &Feature) -> Option<Settings> {
            let mut settings = [feature.bytes, 0, 0, 0, 0, 0];
            // SAFETY: `settings` buffer is 24 bytes >= `feature.bytes` and initialized with `cbSize`.
            let done = unsafe {
                system_parameters()?(feature.read, feature.bytes, settings.as_mut_ptr().cast(), 0)
            };
            (done != 0).then_some(settings)
        }

        fn saved(&self, feature: &Feature) -> Option<u32> {
            const HKEY_CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;
            const RRF_RT_REG_SZ: u32 = 2;
            let path: Vec<u16> =
                format!("Control Panel\\Accessibility\\{}\0", feature.key).encode_utf16().collect();
            let name: Vec<u16> = "Flags\0".encode_utf16().collect();
            let mut text = [0u16; 16];
            let mut bytes = size_of_val(&text) as u32;
            // SAFETY: NUL-terminated UTF-16 subkey/value names and valid output buffer of `bytes` length.
            let failed = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    path.as_ptr(),
                    name.as_ptr(),
                    RRF_RT_REG_SZ,
                    null_mut(),
                    text.as_mut_ptr().cast(),
                    &mut bytes,
                )
            };
            let end = text.iter().position(|&c| c == 0)?;
            if failed != 0 {
                None
            } else {
                String::from_utf16_lossy(&text[..end]).trim().parse().ok()
            }
        }

        fn write(&self, feature: &Feature, mut settings: Settings) -> bool {
            // SAFETY: `settings` buffer is 24 bytes >= `feature.bytes`; `fWinIni == 0` avoids registry writes.
            system_parameters().is_some_and(|call| {
                unsafe { call(feature.write, feature.bytes, settings.as_mut_ptr().cast(), 0) != 0 }
            })
        }
    }
}

#[cfg(not(windows))]
mod system {
    use super::{Feature, Keyboard, Settings};

    pub(super) struct Windows;

    impl Keyboard for Windows {
        fn read(&self, _: &Feature) -> Option<Settings> {
            None
        }

        fn saved(&self, _: &Feature) -> Option<u32> {
            None
        }

        fn write(&self, _: &Feature, _: Settings) -> bool {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    struct MockPc {
        settings: RefCell<[Settings; 3]>,
        saved: [u32; 3],
        writes: Cell<usize>,
        refuses: bool,
        crashes: Option<&'static AtomicBool>,
    }

    impl Keyboard for MockPc {
        fn read(&self, feature: &Feature) -> Option<Settings> {
            let at = FEATURES.iter().position(|f| f.read == feature.read)?;
            Some(self.settings.borrow()[at])
        }

        fn saved(&self, feature: &Feature) -> Option<u32> {
            FEATURES.iter().position(|f| f.key == feature.key).map(|at| self.saved[at])
        }

        fn write(&self, feature: &Feature, settings: Settings) -> bool {
            if self.refuses {
                return false;
            }
            if let Some(ended) = self.crashes {
                ended.store(true, Ordering::SeqCst);
            }
            let at = FEATURES.iter().position(|f| f.write == feature.write).unwrap();
            self.settings.borrow_mut()[at] = settings;
            self.writes.set(self.writes.get() + 1);
            true
        }
    }

    fn mock_pc(flags: [u32; 3]) -> MockPc {
        let [sticky, toggle, filter] = flags;
        let settings = [
            [8, sticky, 0, 0, 0, 0],
            [8, toggle, 0, 0, 0, 0],
            [24, filter, 1000, 1000, 500, 0],
        ];
        MockPc {
            settings: RefCell::new(settings),
            saved: flags,
            writes: Cell::new(0),
            refuses: false,
            crashes: None,
        }
    }

    fn empty_held() -> Held {
        std::array::from_fn(|_| std::array::from_fn(|_| AtomicU32::new(0)))
    }

    fn flags(pc: &MockPc) -> [u32; 3] {
        pc.settings.borrow().map(|s| s[1])
    }

    const DEFAULT_FLAGS: [u32; 3] = [510, 62, 126];
    const SUPPRESSED_FLAGS: [u32; 3] = [498, 50, 114];

    #[test]
    fn suppresses_shortcuts_in_foreground_and_restores_on_blur() {
        let (pc, held) = (mock_pc(DEFAULT_FLAGS), empty_held());
        let before = *pc.settings.borrow();
        assert_eq!(set_aside(&pc, &held), ["Sticky Keys", "Toggle Keys", "Filter Keys"]);
        assert_eq!(flags(&pc), SUPPRESSED_FLAGS);
        assert_eq!(pc.settings.borrow()[2][2..], before[2][2..]);
        assert!(set_aside(&pc, &held).is_empty());
        assert_eq!(put_back(&pc, &held), ["Sticky Keys", "Toggle Keys", "Filter Keys"]);
        assert_eq!(*pc.settings.borrow(), before);
        assert!(put_back(&pc, &held).is_empty());
        assert_eq!(pc.writes.get(), 6);
    }

    #[test]
    fn leaves_enabled_accessibility_features_untouched() {
        let (pc, held) = (mock_pc([510 | IN_USE, 50, 126 | IN_USE]), empty_held());
        assert!(set_aside(&pc, &held).is_empty() && put_back(&pc, &held).is_empty());
        assert_eq!((flags(&pc), pc.writes.get()), ([511, 50, 127], 0));
    }

    #[test]
    fn recovers_shortcuts_left_suppressed_by_earlier_killed_run() {
        let (mut pc, held) = (mock_pc(SUPPRESSED_FLAGS), empty_held());
        pc.saved = DEFAULT_FLAGS;
        assert_eq!(set_aside(&pc, &held).len(), 3);
        assert_eq!(flags(&pc), SUPPRESSED_FLAGS);
        assert_eq!(put_back(&pc, &held).len(), 3);
        assert_eq!(flags(&pc), DEFAULT_FLAGS);
    }

    #[test]
    fn preserves_external_changes_and_handles_end_race() {
        let (pc, held) = (mock_pc(DEFAULT_FLAGS), empty_held());
        set_aside(&pc, &held);
        pc.settings.borrow_mut()[0][1] = 511;
        assert_eq!(put_back(&pc, &held), ["Toggle Keys", "Filter Keys"]);
        assert_eq!(flags(&pc), [511, 62, 126]);

        static ENDED: AtomicBool = AtomicBool::new(false);
        let (mut pc2, held2) = (mock_pc(DEFAULT_FLAGS), empty_held());
        pc2.crashes = Some(&ENDED);
        turned(&pc2, &held2, true, &ENDED);
        assert_eq!(flags(&pc2), DEFAULT_FLAGS);
    }
}
