//! A warning on the screen when Windows is almost out of commit: the memory it can
//! still promise, counted with what the page files may still grow by
//! (`crate::residency::available_commit`).
//!
//! Why: when commit runs out, allocations fail in the whole process. Reports in
//! v2026.12.02.01/.02 showed it as a crash with no card error (swap.free 0.86 GB of
//! 47.5 GB), and before that as pipelines put off by the memory guard
//! (`crate::memguard`, free_commit_mb=543): a black weapon-wheel background and a
//! broken map. Both PCs had a page file too small for the run; the start's own
//! check (`play::memory_warning`) only looks at a fixed page file and only says it
//! on the console.
//!
//! The figures are read every 5 s; under the floor (`VICTORY_LOW_COMMIT_MB`, default
//! 2048; `0` off) it is said once a run, in the log and on the screen for 30 s.

use std::time::{Duration, Instant};

use super::panel::Notice;

/// How often the figures are read.
const EVERY: Duration = Duration::from_secs(5);
/// The floor, when no switch names one.
const FLOOR_MB: u64 = 2048;

const LINES: [&str; 4] = [
    "Windows is almost out of memory (commit)",
    "the game may crash, or menus and the map break",
    "make the page file larger (48-64 GB) or",
    "lower texture quality in F1",
];

/// The floor this run (0: not watched).
fn floor() -> u64 {
    static FLOOR: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *FLOOR.get_or_init(|| floor_of(std::env::var("VICTORY_LOW_COMMIT_MB").ok().as_deref()))
}

/// The floor a switch's value names, in bytes; not a number: the default.
fn floor_of(mb: Option<&str>) -> u64 {
    mb.and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(FLOOR_MB).saturating_mul(1 << 20)
}

/// Whether `free_commit` is under `floor` (a floor of 0 is never reached).
fn low(free_commit: u64, floor: u64) -> bool {
    floor > 0 && free_commit < floor
}

/// Proactive early pressure band (`1.5x` commit floor or `< 3 GiB` free physical
/// RAM when watching is on) where cold file-backed views and background working-set
/// trims engage before commit crosses `floor`.
fn proactive_low(free_commit: u64, free_phys: u64, floor: u64) -> bool {
    const PHYS_PROACTIVE_BYTES: u64 = 3 << 30;
    floor > 0 && (free_commit < floor.saturating_add(floor / 2) || free_phys < PHYS_PROACTIVE_BYTES)
}

/// What is watched, and the notice once it is due.
#[derive(Default)]
pub(super) struct Watch {
    last: Option<Instant>,
    said: bool,
    notice: Option<Notice>,
}

impl Watch {
    /// Reads the figures when they are due, proactively demotes cold file-backed
    /// mirrors and schedules off-thread working-set trims as headroom tightens,
    /// releases idle spare pool blocks below the floor, and gives the notice once.
    pub(super) fn due(&mut self) -> Option<&mut Notice> {
        let floor = floor();
        if floor > 0 {
            let now = Instant::now();
            if self.last.is_none_or(|t| now.duration_since(t) >= EVERY) {
                self.last = Some(now);
                if let Some(m) = crate::residency::memory_status() {
                    let free_commit = crate::residency::available_commit(&m);
                    if low(free_commit, floor) {
                        crate::pool::release_spares_under_pressure();
                        crate::tiles::reclaim_spare_heaps();
                        crate::fileback::sweep_pressure();
                        let _ = crate::memory::trim_under_pressure(free_commit < floor / 2);
                        if !self.said {
                            self.said = true;
                            tracing::warn!(
                                free_commit_mb = free_commit >> 20,
                                free_physical_mb = m.ullAvailPhys >> 20,
                                floor_mb = floor >> 20,
                                "Windows is almost out of commit: allocations may fail and the process end; make the page file larger (VICTORY_LOW_COMMIT_MB; 0 off)"
                            );
                            self.notice = Some(Notice::of(&LINES));
                        }
                    } else if proactive_low(free_commit, m.ullAvailPhys, floor) {
                        crate::fileback::sweep_pressure();
                        let _ = crate::memory::trim_under_pressure(false);
                    }
                }
            }
        } else {
            self.said = true;
        }
        self.notice.as_mut().filter(|n| n.showing())
    }
}

#[cfg(test)]
mod tests {
    use super::{FLOOR_MB, LINES, floor_of, low, proactive_low};

    #[test]
    fn the_floor_is_the_switch_or_the_default() {
        assert_eq!(floor_of(None), FLOOR_MB << 20);
        assert_eq!(floor_of(Some("x")), FLOOR_MB << 20);
        assert_eq!(floor_of(Some(" 512 ")), 512 << 20);
        assert_eq!(floor_of(Some("0")), 0);
    }

    #[test]
    fn under_the_floor_is_low_and_zero_is_off() {
        assert!(low(1 << 30, 2 << 30));
        assert!(!low(3 << 30, 2 << 30));
        assert!(!low(0, 0));
    }

    /// The lines fit the notice's width.
    #[test]
    fn the_lines_fit() {
        assert!(LINES.iter().all(|l| l.len() <= 52));
    }

    #[test]
    fn proactive_low_engages_before_hard_floor_and_respects_zero_floor() {
        let floor = 2u64 << 30;
        // 2.5 GiB commit free (> 2 GiB floor, < 3 GiB proactive band): proactive engages.
        assert!(!low(2560 << 20, floor));
        assert!(proactive_low(2560 << 20, 8 << 30, floor));
        // Plenty of commit, but < 3 GiB physical RAM free: proactive engages.
        assert!(proactive_low(10 << 30, 2 << 30, floor));
        // Plenty of both: neither engages.
        assert!(!proactive_low(4 << 30, 6 << 30, floor));
        // Disabled (`floor == 0`): never engages.
        assert!(!proactive_low(0, 0, 0));
    }
}
