//! How many processors this process may use.

use std::num::NonZero;

/// The logical processors this process may run on. The standard library
/// counts the whole PC on Windows; a process limited to some of them, by the
/// player or a tool, would start threads for processors it cannot use.
/// `None` where the system does not say.
pub fn processors() -> Option<NonZero<usize>> {
    let all = std::thread::available_parallelism().ok()?;
    Some(limited(all, affinity()))
}

/// `all`, or as many as `mask` has. 0 is no answer: a process spanning
/// several processor groups gets it.
fn limited(all: NonZero<usize>, mask: usize) -> NonZero<usize> {
    NonZero::new(mask.count_ones() as usize).map_or(all, |n| n.min(all))
}

#[cfg(windows)]
fn affinity() -> usize {
    #[link(name = "kernel32", kind = "raw-dylib")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn GetProcessAffinityMask(process: *mut std::ffi::c_void, own: *mut usize, system: *mut usize) -> i32;
    }
    let (mut own, mut system) = (0usize, 0usize);
    // SAFETY: the process's own pseudo handle and two values of ours.
    if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut own, &mut system) } == 0 || own == system {
        return 0;
    }
    own
}

#[cfg(not(windows))]
fn affinity() -> usize {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_lowers_the_count_and_no_answer_keeps_it() {
        let n = |v| NonZero::new(v).unwrap();
        assert_eq!(limited(n(24), 0), n(24));
        assert_eq!(limited(n(24), 0xFFF), n(12));
        assert_eq!(limited(n(4), 0xFFF), n(4));
        assert!(processors().is_some());
    }
}
