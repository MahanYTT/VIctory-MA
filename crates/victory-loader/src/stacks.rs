//! Where every thread is: `VICTORY_STACKS=<seconds>[,<seconds>...]` prints
//! each thread's unwound stack as `module+rva` that many seconds after
//! [`dump_stacks_on_schedule`], to find what a title waits on.

use std::ffi::c_void;
use std::io::Write;

use windows_sys::Wdk::System::Threading::{
    NtQueryInformationThread, ThreadBasicInformation, ThreadQuerySetWin32StartAddress,
};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT, CONTEXT_FULL_AMD64, GetThreadContext, RtlLookupFunctionEntry,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetCurrentThreadId, GetThreadDescription, OpenThread, ResumeThread,
    SuspendThread, THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION, THREAD_SUSPEND_RESUME,
};

use crate::crash::{MAX_FRAMES, locate, unwind_into};

/// Reads `VICTORY_STACKS` and, if set, starts a thread that prints every
/// thread's stack at each listed time (seconds from now).
pub fn dump_stacks_on_schedule() {
    let Ok(list) = std::env::var("VICTORY_STACKS") else {
        return;
    };
    let mut times: Vec<f64> = list
        .split(',')
        .filter_map(|t| t.trim().parse().ok())
        .collect();
    times.sort_by(f64::total_cmp);
    let start = std::time::Instant::now();
    std::thread::spawn(move || {
        for t in times {
            let at = std::time::Duration::from_secs_f64(t.max(0.0));
            std::thread::sleep(at.saturating_sub(start.elapsed()));
            dump_stacks();
        }
    });
}

/// `THREAD_BASIC_INFORMATION` (ntddk).
#[repr(C)]
struct BasicInfo {
    exit_status: i32,
    teb: *const usize,
    client_id: [usize; 2],
    affinity: usize,
    priority: i32,
    base_priority: i32,
}

/// `GetThreadContext` wants a 16-byte aligned context.
#[repr(C, align(16))]
struct Aligned(CONTEXT);

/// A thread of this process, held open for repeated inspection.
pub struct Thread {
    id: u32,
    handle: HANDLE,
    /// Its TEB pointer, valid for the lifetime of the thread.
    teb: *const usize,
}

impl Thread {
    /// Returns every other live thread in the current process.
    pub fn others() -> Vec<Thread> {
        ids_of_others().into_iter().filter_map(Thread::open).collect()
    }

    fn open(id: u32) -> Option<Thread> {
        let access = THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION;
        // SAFETY: opens a thread belonging to our own process.
        let handle = unsafe { OpenThread(access, 0, id) };
        if handle.is_null() {
            return None;
        }
        let mut thread = Thread { id, handle, teb: std::ptr::null() };
        thread.teb = thread.basic()?.teb;
        (!thread.teb.is_null()).then_some(thread)
    }

    /// OS thread identifier.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Thread description string, if set.
    pub fn name(&self) -> String {
        name_of(self.handle)
    }

    /// Suspends the thread briefly and unwinds its stack into `frames`.
    pub fn stack(&self, frames: &mut Vec<u64>) {
        frames.clear();
        frames.reserve(MAX_FRAMES);
        // SAFETY: zeroed is a valid CONTEXT.
        let mut context = Aligned(unsafe { std::mem::zeroed() });
        context.0.ContextFlags = CONTEXT_FULL_AMD64;
        // SAFETY: suspends another thread of our process, reads its TEB stack bounds
        // (+8 base, +0x10 limit) and context without allocating, then resumes it.
        unsafe {
            if SuspendThread(self.handle) == u32::MAX {
                return;
            }
            if GetThreadContext(self.handle, &mut context.0) != 0 {
                let (high, low) = (self.teb.add(1).read_volatile(), self.teb.add(2).read_volatile());
                unwind_into(context.0, low, high, frames);
            }
            ResumeThread(self.handle);
        }
    }

    /// Start address of the function covering `address`, or `address` itself if unknown.
    pub fn function(address: u64) -> u64 {
        let mut image = 0;
        // SAFETY: looks up the unwind entry covering `address` without taking ownership.
        unsafe {
            let entry = RtlLookupFunctionEntry(address, &mut image, std::ptr::null_mut());
            if entry.is_null() { address } else { image + u64::from((*entry).BeginAddress) }
        }
    }

    fn basic(&self) -> Option<BasicInfo> {
        let mut info = BasicInfo {
            exit_status: 0,
            teb: std::ptr::null(),
            client_id: [0; 2],
            affinity: 0,
            priority: 0,
            base_priority: 0,
        };
        // SAFETY: writes `info`, whose layout and size match `THREAD_BASIC_INFORMATION`.
        let status = unsafe {
            NtQueryInformationThread(
                self.handle,
                ThreadBasicInformation,
                (&raw mut info).cast(),
                size_of::<BasicInfo>() as u32,
                std::ptr::null_mut(),
            )
        };
        (status == 0).then_some(info)
    }
}

impl Drop for Thread {
    fn drop(&mut self) {
        // SAFETY: closes the thread handle opened by `Thread::open`.
        unsafe { CloseHandle(self.handle) };
    }
}

fn ids_of_others() -> Vec<u32> {
    // SAFETY: plain queries and a snapshot of this process's threads.
    let (me, process, snapshot) = unsafe {
        (
            GetCurrentThreadId(),
            GetCurrentProcessId(),
            CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0),
        )
    };
    let mut ids = Vec::new();
    if snapshot == INVALID_HANDLE_VALUE {
        return ids;
    }
    // SAFETY: zeroed is a valid THREADENTRY32; its size is set before use.
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<THREADENTRY32>() as u32;
    // SAFETY: `snapshot` is open; `entry` is sized.
    let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == process && entry.th32ThreadID != me {
            ids.push(entry.th32ThreadID);
        }
        // SAFETY: as above.
        more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    // SAFETY: we opened it.
    unsafe { CloseHandle(snapshot) };
    ids
}

/// Prints every other thread's stack to stderr.
pub fn dump_stacks() {
    let threads = Thread::others();
    let mut stderr = std::io::stderr();
    let _ = writeln!(stderr, "victory: stacks of {} threads", threads.len());
    let mut frames = Vec::new();
    for thread in threads {
        thread.stack(&mut frames);
        let (priority, base) = thread.basic().map_or((0, 0), |b| (b.priority, b.base_priority));
        let _ = writeln!(
            stderr,
            "  thread {} \"{}\" start {} priority {priority} (base {base})",
            thread.id,
            thread.name(),
            locate(start_of(thread.handle))
        );
        for (i, &pc) in frames.iter().enumerate() {
            let _ = writeln!(stderr, "    #{i:<2} {}", locate(pc as usize));
        }
    }
}

fn start_of(thread: HANDLE) -> usize {
    let mut start = 0usize;
    // SAFETY: writes one pointer-sized start address.
    unsafe {
        NtQueryInformationThread(
            thread,
            ThreadQuerySetWin32StartAddress,
            (&raw mut start).cast(),
            size_of::<usize>() as u32,
            std::ptr::null_mut(),
        )
    };
    start
}

fn name_of(thread: HANDLE) -> String {
    let mut name = std::ptr::null_mut();
    // SAFETY: the system allocates the string; we free it with LocalFree.
    unsafe {
        if GetThreadDescription(thread, &mut name) < 0 || name.is_null() {
            return String::new();
        }
        let len = (0..).take_while(|&i| *name.add(i) != 0).count();
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(name, len));
        LocalFree(name.cast::<c_void>());
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

    static AT: AtomicU32 = AtomicU32::new(0);

    #[inline(never)]
    fn stands_here(go_on: &std::sync::mpsc::Receiver<()>) -> u32 {
        // SAFETY: plain thread ID query.
        AT.store(unsafe { GetCurrentThreadId() }, SeqCst);
        go_on.recv().unwrap();
        AT.fetch_add(1, SeqCst)
    }

    #[test]
    fn a_thread_is_looked_at_and_goes_on() {
        let (go_on, waits) = std::sync::mpsc::channel();
        let one = std::thread::Builder::new().name("victory-stack-wait".into()).spawn(move || stands_here(&waits)).unwrap();
        while AT.load(SeqCst) == 0 {
            std::thread::yield_now();
        }
        let id = AT.load(SeqCst);
        let all = Thread::others();
        // SAFETY: plain thread ID query.
        assert!(all.iter().all(|t| t.id() != unsafe { GetCurrentThreadId() }));
        let thread = all.into_iter().find(|t| t.id() == id).expect("worker thread listed");
        assert_eq!(thread.name(), "victory-stack-wait");
        let (mut frames, here) = (Vec::new(), Thread::function(stands_here as *const () as u64));
        let found = |frames: &[u64]| frames.iter().skip(1).any(|&pc| Thread::function(pc) == here);
        for _ in 0..1000 {
            thread.stack(&mut frames);
            if found(&frames) {
                break;
            }
            std::thread::yield_now();
        }
        assert!(found(&frames), "{:?}", frames.iter().map(|&pc| locate(pc as usize)).collect::<Vec<_>>());
        go_on.send(()).unwrap();
        assert_eq!(one.join().unwrap(), id);
        thread.stack(&mut frames);
        assert!(frames.is_empty());
        assert_eq!(Thread::function(0x10), 0x10);
    }
}
