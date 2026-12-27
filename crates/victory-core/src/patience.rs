//! Retry helper for transient Windows filesystem errors (antivirus scans,
//! sharing violations, waking disks).
use std::io::{Error, ErrorKind, Result as Io};
use std::time::{Duration, Instant};

/// Deadline until which transient OS I/O errors are retried with exponential backoff.
pub struct Patience(Instant);

impl Patience {
    pub fn of(lasts: Duration) -> Patience {
        Patience(Instant::now() + lasts)
    }

    /// Runs `does`, retrying transient Windows errors until it succeeds, fails
    /// permanently, or reaches the deadline.
    pub fn with<T>(&self, does: impl Fn() -> Io<T>) -> Io<T> {
        let passes = |e: &Error| of_windows(e) && ![ErrorKind::NotFound, ErrorKind::StorageFull].contains(&e.kind());
        let mut pause = Duration::from_millis(10);
        loop {
            match does() {
                Err(e) if passes(&e) && Instant::now() + pause < self.0 => std::thread::sleep(pause),
                done => return done,
            }
            pause = (pause * 2).min(Duration::from_millis(500));
        }
    }
}

/// Returns `true` when `e` originated from a Windows OS error code.
pub fn of_windows(e: &Error) -> bool {
    e.raw_os_error().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn what_passes_is_tried_again_and_nothing_else() {
        const SHARING_VIOLATION: i32 = 32;
        const DISK_FULL: i32 = 112;
        const FILE_NOT_FOUND: i32 = 2;
        let tries = Cell::new(0);
        let fails = |error: fn() -> Error, until: u32| {
            tries.set(0);
            let does = || {
                tries.set(tries.get() + 1);
                if tries.get() < until { Err(error()) } else { Ok(tries.get()) }
            };
            Patience::of(Duration::from_millis(200)).with(does).map_err(|e| e.raw_os_error())
        };
        assert_eq!(fails(|| Error::from_raw_os_error(SHARING_VIOLATION), 4), Ok(4));
        assert_eq!((fails(|| Error::from_raw_os_error(DISK_FULL), 4), tries.get()), (Err(Some(DISK_FULL)), 1));
        assert_eq!((fails(|| Error::from_raw_os_error(FILE_NOT_FOUND), 4), tries.get()), (Err(Some(FILE_NOT_FOUND)), 1));
        assert_eq!((fails(|| Error::other("invalid data"), 4), tries.get()), (Err(None), 1));
        let began = Instant::now();
        assert_eq!(fails(|| Error::from_raw_os_error(SHARING_VIOLATION), u32::MAX), Err(Some(SHARING_VIOLATION)));
        assert!(began.elapsed() <= Duration::from_millis(400) && tries.get() > 3);
    }
}
