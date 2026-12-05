//! The floors the driver's shader compiles are held to, and what a refused
//! compile is told to its maker.
//!
//! It sits beside the pressure switch of `crate::residency`, which it does not
//! replace: that switch limits optional work (texture prefetch, idle upload
//! storage) from the same system figures; this is the admission of one thing
//! that cannot be undone half way, a compile inside the driver.
//!
//! Why: the card's shader compiler runs inside our process and takes
//! gigabytes for a big program. Where it finds no memory it ends the process
//! (`ptxas fatal: Memory allocation failure`), and an allocation that fails
//! in a driver library cannot be caught, so it has to be kept from
//! happening: before the driver is asked to compile, the commit the PC can
//! still promise is looked at (`crate::compilemem`).
//!
//! Commit is the hard limit (`VICTORY_COMMIT_FLOOR_MB`, default 1024: commit
//! that must remain; `0` turns that check off). Between that hard floor and
//! `COMMIT_THROTTLE_MB` (4096 MB) compiles serialize one at a time via
//! [`Verdict::Throttle`] instead of hard-refusing every shader when a PC's
//! system-managed pagefile has not yet grown or commit sits in the 1–4 GB
//! band. Free physical memory is also a soft throttle
//! (`VICTORY_MEMORY_FLOOR_MB`, default 1024; `0` off): under it nothing is
//! refused for that alone, compiles are let start one at a time. A floor of
//! 3072 refused 4,182 compiles in one run.
//!
//! The commit left is counted as `crate::residency` counts it: the limit of
//! the moment plus what the pagefiles may still grow by
//! (`residency::available_commit`, `VICTORY_COMMIT_GROWTH=0` for the limit
//! alone). Counted from the limit of the moment alone (`ullAvailPageFile`),
//! a system-managed pagefile kept the guard at its floor through the whole
//! world load: 1,325 to 1,354 compiles put off in each of three runs (RTX
//! 5080, 32 GB, Series X, 1440p and 4K), the draws of those pipelines dropped
//! and the game at 0.1 to 0.2 fps, with 3.9 GB left under the limit of the
//! moment while the residency pass saw 83 GB that could still be committed.
//!
//! shortcut: the figures are the system's, read when asked, with no
//! reservation: two threads that ask together can both be let through. The
//! floors are large against any one compile, which covers that.

use std::sync::atomic::{AtomicU64, Ordering};

const PHYSICAL_FLOOR_MB: u64 = 1024;
const COMMIT_FLOOR_MB: u64 = 1024;
const COMMIT_THROTTLE_MB: u64 = 4096;

/// What the system says is free.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Figures {
    /// The PC's physical memory.
    pub(crate) physical: u64,
    /// Physical memory available now.
    pub(crate) free_physical: u64,
    /// Commit that can still be promised: the commit limit less the commit,
    /// plus what the pagefiles may still grow by.
    pub(crate) free_commit: u64,
}

/// What must remain free after a compile starts (0: not checked).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Floors {
    pub(crate) physical: u64,
    pub(crate) commit: u64,
}

/// The answer for one compile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Allow,
    /// Free physical memory would fall under its (soft) floor: nothing is
    /// refused for that alone ([`Verdict::refuses`]).
    Throttle,
    /// The commit left would fall under its floor.
    Commit,
    /// The graphics driver returned `E_OUTOFMEMORY` (`0x8007000E`) even though
    /// Windows commit headroom may remain (internal compiler / shader heap cap).
    DriverOom,
}

impl Verdict {
    /// Whether the compile is turned down: commit floor or driver `E_OUTOFMEMORY`.
    pub(crate) fn refuses(self) -> bool {
        matches!(self, Verdict::Commit | Verdict::DriverOom)
    }

    fn text(self) -> &'static str {
        match self {
            Verdict::Allow => "allowed",
            Verdict::Throttle => "free physical memory or commit would fall under its soft floor",
            Verdict::Commit => "the commit left would fall under its floor",
            Verdict::DriverOom => "the graphics driver returned E_OUTOFMEMORY (internal compiler/shader heap limit)",
        }
    }
}

/// The floors the switches name; a value that is not a number is the default.
pub(crate) fn floors_of(physical_mb: Option<&str>, commit_mb: Option<&str>) -> Floors {
    let mb = |v: Option<&str>, default: u64| {
        v.and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(default).saturating_mul(1 << 20)
    };
    Floors { physical: mb(physical_mb, PHYSICAL_FLOOR_MB), commit: mb(commit_mb, COMMIT_FLOOR_MB) }
}

/// Whether `size` more bytes may be taken. Unknown figures (the call failed)
/// let it through: nothing is known to be wrong.
pub(crate) fn decide(size: u64, figures: Option<Figures>, floors: Floors) -> Verdict {
    let Some(f) = figures else {
        return Verdict::Allow;
    };
    if floors.commit > 0 {
        let left = f.free_commit.saturating_sub(size);
        if left < floors.commit {
            return Verdict::Commit;
        }
        if left < floors.commit.max(COMMIT_THROTTLE_MB * (1 << 20)) {
            return Verdict::Throttle;
        }
    }
    if floors.physical > 0 && f.free_physical.saturating_sub(size) < floors.physical {
        return Verdict::Throttle;
    }
    Verdict::Allow
}

/// The system's figures now (`crate::residency`'s own query), counting up to
/// 1536 MiB of growable system-managed pagefile headroom so compiles are not
/// needlessly deadlocked below the 1024 MiB hard commit floor right before
/// Windows expands the pagefile.
pub(crate) fn figures_now() -> Option<Figures> {
    let m = crate::residency::memory_status()?;
    Some(Figures {
        physical: m.ullTotalPhys,
        free_physical: m.ullAvailPhys,
        free_commit: crate::residency::effective_free_commit(&m),
    })
}

/// The floors of this run.
pub(crate) fn floors() -> Floors {
    static FLOORS: std::sync::OnceLock<Floors> = std::sync::OnceLock::new();
    *FLOORS.get_or_init(|| {
        let floors = floors_of(
            std::env::var("VICTORY_MEMORY_FLOOR_MB").ok().as_deref(),
            std::env::var("VICTORY_COMMIT_FLOOR_MB").ok().as_deref(),
        );
        let commit_throttle = if floors.commit > 0 {
            floors.commit.max(COMMIT_THROTTLE_MB * (1 << 20))
        } else {
            0
        };
        tracing::info!(
            physical_mb = floors.physical >> 20,
            commit_mb = floors.commit >> 20,
            commit_throttle_mb = commit_throttle >> 20,
            "memory guard: a driver compile starts one at a time while free physical memory is under the first floor or free commit is under the soft throttle band, and is put off while it would leave commit under the hard commit floor (VICTORY_MEMORY_FLOOR_MB, VICTORY_COMMIT_FLOOR_MB; 0 turns a check off)"
        );
        floors
    })
}

/// Compiles refused (put off), since the start.
static REFUSED: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// Set when a compile on this thread was refused for the PC's memory
    /// ([`take_deferred`]).
    static DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A compile the gate (`crate::compilemem`) did not let start: counted, said
/// in the log (the first, and every power of two after), and told to the
/// pipeline's maker, which makes the pipeline again later.
pub(crate) fn refuse_compile(what: &str, verdict: Verdict, figures: Option<Figures>) {
    let n = REFUSED.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 || n.is_power_of_two() {
        tracing::warn!(
            what,
            so_far = n,
            free_physical_mb = figures.map_or(0, |f| f.free_physical >> 20),
            free_commit_mb = figures.map_or(0, |f| f.free_commit >> 20),
            reason = verdict.text(),
            "memory guard: a compile is put off (it is made again later; the process goes on)"
        );
    }
    DEFERRED.set(true);
}

/// Whether a compile on this thread was refused by the guard since the last
/// call. A pipeline whose compile was refused so is not refused for good: it
/// is made again later (`pipeline::make`).
pub(crate) fn take_deferred() -> bool {
    DEFERRED.replace(false)
}

/// Whether a compile on this thread was refused since [`take_deferred`]
/// (looked at, not taken).
pub(crate) fn deferred() -> bool {
    DEFERRED.get()
}

/// Guard refusals and real allocation failures are transient, not evidence
/// that the host cannot implement this pipeline. Keep them out of the
/// permanent refusal table and let Pending retry after its cooldown.
pub(crate) fn defer_oom(error: &windows::core::Error) -> bool {
    if deferred() {
        return true;
    }
    if error.code() != windows::Win32::Foundation::E_OUTOFMEMORY {
        return false;
    }
    crate::residency::allocation_error(error);
    DEFERRED.set(true);
    static REAL_OOM: AtomicU64 = AtomicU64::new(0);
    let n = REAL_OOM.fetch_add(1, Ordering::Relaxed) + 1;
    if n.is_power_of_two() {
        tracing::warn!(so_far = n, "driver allocation failed: pipeline will be retried after memory cooldown");
    }
    true
}

/// Like [`defer_oom`], additionally marking `driver_oom` only when the
/// failure came from D3D12 rather than our pre-compile admission guard.
pub(crate) fn defer_oom_into(error: &windows::core::Error, driver_oom: Option<&mut bool>) -> bool {
    if deferred() {
        return true;
    }
    if defer_oom(error) {
        if let Some(oom) = driver_oom {
            *oom = true;
        }
        return true;
    }
    false
}

/// The error a refused compile gives: what the driver itself gives when it
/// finds no memory.
pub(crate) fn refusal() -> windows::core::Error {
    windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY)
}

#[cfg(test)]
mod tests {
    use super::{Figures, Floors, Verdict, decide, floors_of};

    const MB: u64 = 1 << 20;
    const GB: u64 = 1 << 30;

    fn figures(free_physical: u64, free_commit: u64) -> Option<Figures> {
        Some(Figures { physical: 31 * GB, free_physical, free_commit })
    }

    fn floors() -> Floors {
        floors_of(None, None)
    }

    #[test]
    fn the_defaults_are_one_gb_of_memory_and_commit_with_four_gb_throttle() {
        assert_eq!(floors(), Floors { physical: GB, commit: GB });
        assert_eq!(floors_of(Some(" 1024 "), Some("0")), Floors { physical: GB, commit: 0 });
        assert_eq!(floors_of(Some("many"), Some("")), floors(), "what is not a number is the default");
    }

    #[test]
    fn plenty_of_room_lets_a_compile_through() {
        assert_eq!(decide(GB, figures(20 * GB, 40 * GB), floors()), Verdict::Allow);
        // Just over the 4 GB soft commit throttle: allowed.
        assert_eq!(decide(GB, figures(2 * GB, 5 * GB), floors()), Verdict::Allow);
        // Inside the 1–4 GB commit band: throttled (1 at a time), never refused.
        assert_eq!(decide(GB, figures(20 * GB, 3 * GB), floors()), Verdict::Throttle);
        assert_eq!(decide(0, figures(12 * GB, 3553 * MB), floors()), Verdict::Throttle);
        assert!(!decide(0, figures(12 * GB, 3553 * MB), floors()).refuses());
    }

    #[test]
    fn free_memory_under_its_floor_throttles_and_refuses_nothing() {
        assert_eq!(decide(0, figures(GB - 1, 40 * GB), floors()), Verdict::Throttle);
        assert_eq!(decide(64 * MB, figures(GB + 63 * MB, 40 * GB), floors()), Verdict::Throttle);
        assert_eq!(decide(64 * MB, figures(GB + 64 * MB, 40 * GB), floors()), Verdict::Allow);
        // More than is free: throttled, not wrapped around, and not refused.
        let v = decide(40 * GB, figures(2 * GB, 400 * GB), floors());
        assert_eq!(v, Verdict::Throttle);
        assert!(!v.refuses());
        // Commit comes first: with both short the answer is the hard one.
        assert_eq!(decide(0, figures(0, 0), floors()), Verdict::Commit);
        assert!(Verdict::Commit.refuses() && !Verdict::Allow.refuses());
    }

    #[test]
    fn commit_under_its_floor_refuses_even_with_free_memory() {
        assert_eq!(decide(0, figures(20 * GB, GB - 1), floors()), Verdict::Commit);
        assert_eq!(decide(GB, figures(20 * GB, GB + GB - 1), floors()), Verdict::Commit);
        assert_eq!(decide(GB, figures(20 * GB, 2 * GB), floors()), Verdict::Throttle);
        assert_eq!(decide(GB, figures(20 * GB, 5 * GB), floors()), Verdict::Allow);
    }

    #[test]
    fn a_floor_of_zero_is_not_checked_and_unknown_figures_let_it_through() {
        let off = floors_of(Some("0"), Some("0"));
        assert_eq!(decide(40 * GB, figures(0, 0), off), Verdict::Allow);
        assert_eq!(decide(40 * GB, None, floors()), Verdict::Allow);
        let commit_only = floors_of(Some("0"), None);
        assert_eq!(decide(0, figures(0, 40 * GB), commit_only), Verdict::Allow);
        assert_eq!(decide(0, figures(0, 3 * GB), commit_only), Verdict::Throttle);
        assert_eq!(decide(40 * GB, figures(40 * GB, 0), commit_only), Verdict::Commit);
    }

    #[test]
    fn a_compile_refused_for_memory_is_told_to_its_maker_once() {
        super::take_deferred();
        assert!(!super::deferred());
        super::refuse_compile("a test", Verdict::Commit, figures(GB, 2 * GB));
        assert!(super::deferred(), "looking does not take it");
        assert!(super::take_deferred(), "refused: told");
        assert!(!super::take_deferred(), "and taken");
    }

    #[test]
    fn allocation_failure_is_retryable_but_invalid_argument_is_not() {
        super::take_deferred();
        let invalid = windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG);
        assert!(!super::defer_oom(&invalid));
        assert!(!super::take_deferred());
        assert!(super::defer_oom(&super::refusal()));
        assert!(super::take_deferred());
    }

    #[test]
    fn defer_oom_into_only_flags_driver_oom_when_not_already_guarded() {
        super::take_deferred();
        super::refuse_compile("guard-test", Verdict::Commit, figures(2 * GB, 900 * MB));
        let mut driver_oom = false;
        assert!(super::defer_oom_into(&super::refusal(), Some(&mut driver_oom)));
        assert!(!driver_oom, "memguard deferral must not be misattributed as D3D12 E_OUTOFMEMORY");
        assert!(super::take_deferred());

        let mut driver_oom = false;
        assert!(super::defer_oom_into(&super::refusal(), Some(&mut driver_oom)));
        assert!(driver_oom, "un-guarded E_OUTOFMEMORY must mark driver_oom");
        assert!(super::take_deferred());
    }
}