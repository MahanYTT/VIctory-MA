//! A book of the title's write faults on guarded view memory
//! (`VICTORY_FAULT_BOOK=<file>`; builds with diagnostics): which block, when
//! in the frame, what it waited for, and what else happened to the block
//! (taken by a refresh, asked about), for 40 frames from each of the times
//! `VICTORY_FAULT_BOOK_AT` gives (seconds after the start; 150,210,270 unless
//! given). Written as `<file>.<n>.bin`, records of 40 bytes: ticks of the
//! performance counter, two words, thread, what.
#![cfg(feature = "diagnostics")]

use std::sync::atomic::{
    AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
};
use std::sync::{Mutex, OnceLock};

/// What a record is of.
#[derive(Clone, Copy)]
#[repr(u32)]
pub(crate) enum What {
    /// A frame ended (a: its number).
    Frame = 0,
    /// A write fault opened block `a`; b: blocks opened with it (the upper
    /// 32 bits), nanoseconds of waiting for the guards' lock; c: nanoseconds
    /// with it.
    Fault = 1,
    /// Blocks `[a, b)` were found written, or never taken, and made read-only.
    Taken = 2,
    /// `[a, b)` was asked about and known unwritten by its bits.
    Known = 3,
    /// `[a, b)` was asked about block by block; c: how many were written.
    Asked = 4,
    /// We opened block `a` ourselves.
    Ours = 5,
    /// Another view of a page taken, block `a`, was made read-only.
    Alias = 6,
    /// A fault on block `a` that someone else had opened; b: nanoseconds.
    Open = 7,
    /// The instruction at `a` made the fault before (block `b`).
    Site = 9,
    /// A store (the instruction at `a`) was done beside the guard of block
    /// `b`.
    Stored = 10,
    /// A write fault opened block `a` without the guards' lock
    /// (`VICTORY_FAULT_UNLOCKED`); b: other views of its page told as
    /// written; c: nanoseconds in it.
    Unlocked = 11,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Record {
    at: i64,
    a: u64,
    b: u64,
    c: u64,
    thread: u32,
    what: u32,
}

struct Book {
    session: u64,
    records: Vec<Record>,
}

impl Book {
    const fn new() -> Self {
        Self {
            session: 0,
            records: Vec::new(),
        }
    }

    fn start_session(&mut self, session: u64) {
        self.session = session;
        self.records.clear();
    }

    fn push_for(&mut self, session: u64, record: Record) {
        if session != 0 && self.session == session {
            self.records.push(record);
        }
    }

    fn finish_session(&mut self) -> Vec<Record> {
        self.session = 0;
        std::mem::take(&mut self.records)
    }
}

/// Active capture session id (`0` when no capture session is open).
static ACTIVE_SESSION: AtomicU64 = AtomicU64::new(0);
static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
static BOOK: Mutex<Book> = Mutex::new(Book::new());

fn ticks() -> i64 {
    let mut t = 0;
    // SAFETY: an out pointer of the right size.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut t) };
    t
}

/// Whether records are kept now.
pub(crate) fn on() -> bool {
    ACTIVE_SESSION.load(Acquire) != 0
}

pub(crate) fn note(what: What, a: usize, b: usize, c: u64) {
    let session = ACTIVE_SESSION.load(Acquire);
    if session == 0 {
        return;
    }
    // SAFETY: a question about this thread.
    let thread = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    let record = Record { at: ticks(), a: a as u64, b: b as u64, c, thread, what: what as u32 };
    BOOK.lock().unwrap_or_else(|e| e.into_inner()).push_for(session, record);
}

/// A frame ended.
pub(crate) fn frame() {
    const FRAMES: u64 = 40;
    static SETTINGS: OnceLock<Option<(String, Vec<u64>)>> = OnceLock::new();
    static BEGAN: OnceLock<std::time::Instant> = OnceLock::new();
    static LEFT: AtomicU64 = AtomicU64::new(0);
    static MADE: AtomicU64 = AtomicU64::new(0);
    let began = *BEGAN.get_or_init(std::time::Instant::now);
    let Some((file, times)) = SETTINGS.get_or_init(|| {
        let file = std::env::var("VICTORY_FAULT_BOOK").ok().filter(|f| !f.is_empty())?;
        let times = std::env::var("VICTORY_FAULT_BOOK_AT").unwrap_or_else(|_| "150,210,270".into());
        Some((file, times.split(',').filter_map(|t| t.trim().parse().ok()).collect()))
    }) else {
        return;
    };
    note(What::Frame, crate::frame::current() as usize, 0, 0);
    if on() {
        if LEFT.fetch_sub(1, Relaxed) > 1 {
            return;
        }
        ACTIVE_SESSION.store(0, Release);
        let records = BOOK.lock().unwrap_or_else(|e| e.into_inner()).finish_session();
        let file = format!("{file}.{}.bin", MADE.fetch_add(1, Relaxed));
        std::thread::spawn(move || {
            // SAFETY: plain data, every byte of it written.
            let bytes = unsafe { std::slice::from_raw_parts(records.as_ptr().cast::<u8>(), size_of_val(&records[..])) };
            match std::fs::write(&file, bytes) {
                Ok(()) => tracing::info!(file, records = records.len(), "book of faults written"),
                Err(e) => tracing::warn!(file, %e, "book of faults not written"),
            }
        });
    } else if times.get(MADE.load(Relaxed) as usize).is_some_and(|&t| began.elapsed().as_secs() >= t) {
        let session = NEXT_SESSION.fetch_add(1, Relaxed);
        BOOK.lock().unwrap_or_else(|e| e.into_inner()).start_session(session);
        LEFT.store(FRAMES, Relaxed);
        ACTIVE_SESSION.store(session, Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(a: u64) -> Record {
        Record { at: 1, a, b: 0, c: 0, thread: 1, what: What::Fault as u32 }
    }

    #[test]
    fn records_stay_in_their_capture_session() {
        let mut book = Book::new();
        // Inactive session drops records.
        book.push_for(1, sample(10));
        assert!(book.finish_session().is_empty());

        // Session 1 keeps only session 1 records.
        book.start_session(1);
        book.push_for(1, sample(11));
        book.push_for(2, sample(99));
        let first = book.finish_session();
        assert_eq!(first.iter().map(|r| r.a).collect::<Vec<_>>(), vec![11]);

        // Late session 1 record after finish does not leak into session 2.
        book.push_for(1, sample(12));
        book.start_session(2);
        book.push_for(1, sample(13));
        book.push_for(2, sample(21));
        let second = book.finish_session();
        assert_eq!(second.iter().map(|r| r.a).collect::<Vec<_>>(), vec![21]);
    }
}
