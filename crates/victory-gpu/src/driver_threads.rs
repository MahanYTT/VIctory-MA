//! `VICTORY_DRIVER_CORES=<n>`: while the player is in the world, the driver's
//! shader compiler threads ("D3D Background Thread", up to one per two
//! processors) share `n` processors instead of taking part in all of them.
//!
//! After a start NVIDIA's driver compiles many of the title's shaders again
//! in the background, for minutes, at normal priority. On a processor with
//! few cores that work competes with the threads that make the frame. Their
//! priority must stay: a list thread can wait for them inside
//! `CreateGraphicsPipelineState`, and below normal it waited for seconds
//! (`VICTORY_THROTTLE_NV_COMPILER`). Sharing fewer processors leaves them running
//! at all times. Loading screens give them every processor back.
//!
//! Off unless asked for.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// The processors the title's threads are bound to; 0 when they are not.
static FRAME: AtomicU64 = AtomicU64::new(0);

/// Placement names the processors it bound the title's threads to.
pub fn set_frame_processors(mask: u64) {
    FRAME.store(mask, Relaxed);
}

fn parse(value: Option<&str>) -> Option<u32> {
    value?.trim().parse().ok().filter(|n| (1..64).contains(n))
}

/// The driver threads' processors: all those the title's threads leave free
/// where there are at least `n`, or else the last `n` of the process's.
fn processors(allowed: u64, frame: u64, n: u32) -> u64 {
    let free = if frame == 0 { 0 } else { allowed & !frame };
    if free.count_ones() >= n {
        return free;
    }
    let mut left = allowed;
    while left.count_ones() > n {
        left &= left - 1;
    }
    left
}

/// When the threads were last bound, and to which processors.
struct Bound {
    at: Instant,
    mask: u64,
}

/// Binds the driver's threads for the world (`bulk` false) or gives them
/// every processor back. The driver starts threads as it needs them, so the
/// world's binding is repeated, at most every 5 s.
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) fn sync(bulk: bool) {
    use std::sync::Mutex;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessAffinityMask};
    static WANTED: OnceLock<Option<u32>> = OnceLock::new();
    let Some(n) = *WANTED.get_or_init(|| parse(std::env::var("VICTORY_DRIVER_CORES").ok().as_deref())) else {
        return;
    };
    static LAST: Mutex<Option<Bound>> = Mutex::new(None);
    let Ok(mut last) = LAST.try_lock() else { return };
    let (mut allowed, mut system) = (0usize, 0usize);
    // SAFETY: the process's own handle and two values of ours.
    if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut allowed, &mut system) } == 0 || allowed == 0 {
        return;
    }
    let mask = if bulk { allowed as u64 } else { processors(allowed as u64, FRAME.load(Relaxed), n) };
    let changed = last.as_ref().is_none_or(|b| b.mask != mask);
    if !changed && last.as_ref().is_some_and(|b| b.at.elapsed() < Duration::from_secs(5)) {
        return;
    }
    let threads = bind(mask as usize);
    if changed {
        tracing::info!(
            threads,
            processors = mask.count_ones(),
            mask = format_args!("{mask:#x}"),
            bulk,
            "driver shader compiler threads: processors chosen (VICTORY_DRIVER_CORES)"
        );
    }
    *last = Some(Bound { at: Instant::now(), mask });
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub(crate) fn sync(_bulk: bool) {}

/// Binds every "D3D Background Thread" of this process; how many there were.
#[cfg(all(windows, target_arch = "x86_64"))]
fn bind(mask: usize) -> usize {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, GetThreadDescription, OpenThread, SetThreadAffinityMask, THREAD_QUERY_INFORMATION,
        THREAD_SET_INFORMATION,
    };
    const NAME: &str = "D3D Background Thread";
    let mut bound = 0;
    // SAFETY: a snapshot and thread handles opened and closed here, of this process; the
    // description is the system's string, freed with `LocalFree`.
    unsafe {
        let me = GetCurrentProcessId();
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return 0;
        }
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(snapshot, &mut entry) != 0;
        while more {
            if entry.th32OwnerProcessID == me {
                let thread = OpenThread(THREAD_QUERY_INFORMATION | THREAD_SET_INFORMATION, 0, entry.th32ThreadID);
                if !thread.is_null() {
                    let mut text: *mut u16 = std::ptr::null_mut();
                    if GetThreadDescription(thread, &mut text) >= 0 && !text.is_null() {
                        let named = NAME.encode_utf16().enumerate().all(|(i, c)| *text.add(i) == c);
                        LocalFree(text.cast());
                        if named && SetThreadAffinityMask(thread, mask) != 0 {
                            bound += 1;
                        }
                    }
                    CloseHandle(thread);
                }
            }
            entry.dwSize = size_of::<THREADENTRY32>() as u32;
            more = Thread32Next(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    bound
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_count_turns_it_on() {
        for off in [None, Some(""), Some("0"), Some("off"), Some("64"), Some("-2")] {
            assert_eq!(parse(off), None);
        }
        assert_eq!(parse(Some(" 2 ")), Some(2));
    }

    #[test]
    fn free_processors_come_first_and_the_last_ones_otherwise() {
        assert_eq!(processors(0xFF, 0, 2), 0xC0);
        assert_eq!(processors(0xFF_FFFF, 0xFFF, 4), 0xFF_F000);
        assert_eq!(processors(0xFF, 0x7F, 2), 0xC0);
        assert_eq!(processors(0b1010_1010, 0, 2), 0b1010_0000);
        assert_eq!(processors(0b11, 0, 6), 0b11);
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn a_thread_with_the_drivers_name_is_bound_and_no_other() {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadAffinityMask};
        let own = || {
            // SAFETY: the thread's own mask, changed and put back.
            unsafe {
                let old = SetThreadAffinityMask(GetCurrentThread(), 1);
                SetThreadAffinityMask(GetCurrentThread(), old);
                old
            }
        };
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (ready, started) = std::sync::mpsc::channel::<()>();
        let driver = std::thread::Builder::new()
            .name("D3D Background Thread 0".into())
            .spawn(move || {
                ready.send(()).unwrap();
                wait.recv().unwrap();
                own()
            })
            .unwrap();
        started.recv().unwrap();
        let before = own();
        assert_eq!(bind(1), 1);
        go.send(()).unwrap();
        assert_eq!(driver.join().unwrap(), 1);
        assert_eq!(own(), before);
    }
}
