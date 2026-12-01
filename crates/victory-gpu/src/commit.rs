//! A word at the start when the PC may not be able to commit what the game will ask for.
//!
//! Windows gives memory out of *commit*: RAM plus page file, less what is in use. The game's
//! process commits about 25 GB on the Series S profile and 33 to 40 GB on Series X
//! (docs/memory.md), most of it while the world loads. Where less than that is left, the load
//! stands still with RAM to spare, and the game closes. Three logs of 1 December 2026 (issue 38)
//! ended so: 313 to 980 MB of commit left and 8 to 9.5 GB of RAM free, on a PC of 32 GB with a
//! page file of under 10 GB. All the log said of it was a line about texture prefetch, and the
//! report read "Failed". Handing memory back does not help there: that gives back RAM, and the
//! commit stays.
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

const GIB: u64 = 1 << 30;
/// Commit to have left at the start, by profile: what the process was measured to take
/// (docs/memory.md) and some for what else grows meanwhile.
const WANTED_S: u64 = 32 * GIB;
const WANTED_X: u64 = 40 * GIB;

/// What to say on a PC with `available` bytes of commit left, of a limit of `limit`, and `ram`
/// bytes of RAM, when the game should have `wanted`: nothing while it has them.
pub fn warning(available: u64, limit: u64, ram: u64, wanted: u64) -> Option<String> {
    if available >= wanted {
        return None;
    }
    let gb = |bytes: u64| bytes as f64 / GIB as f64;
    Some(format!(
        "Windows can give the game {:.0} GB more (RAM {:.0} GB + page file {:.0} GB, less what is in use now); \
         the game takes up to {:.0} GB as the world loads. If it stands still there and then closes, this is why: \
         make the page file larger (Settings > System > About > Advanced system settings > Performance > Advanced > \
         Virtual memory: \"System managed size\" on a drive with 40 GB free, or a custom size of 32768 MB or more) \
         and close what else is open",
        gb(available),
        gb(ram),
        gb(limit.saturating_sub(ram)),
        gb(wanted),
    ))
}

/// [`warning`] for this PC and the console profile in use, said in the log too. Once, at the
/// start, before the title has committed anything to speak of.
pub fn said() -> Option<String> {
    // SAFETY: the API fills a structure of ours whose length is set.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: `status` is valid and `dwLength` matches `MEMORYSTATUSEX`.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    if ok == 0 {
        return None;
    }
    let wanted = if crate::console::current() == crate::console::Console::SeriesS { WANTED_S } else { WANTED_X };
    let line = warning(status.ullAvailPageFile, status.ullTotalPageFile, status.ullTotalPhys, wanted)?;
    tracing::warn!(
        target: "victory_gpu::memory",
        available_commit_mb = status.ullAvailPageFile >> 20,
        commit_limit_mb = status.ullTotalPageFile >> 20,
        ram_mb = status.ullTotalPhys >> 20,
        wanted_mb = wanted >> 20,
        "little commit left for the game: {line}"
    );
    Some(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pc_with_too_small_a_page_file_is_told_and_one_with_room_is_not() {
        // Issue 38's PC: 32 GB of RAM and a page file of under 10 GB, a third of it in use.
        let (ram, limit) = (32_443u64 << 20, 42_220u64 << 20);
        let line = warning(28 * GIB, limit, ram, WANTED_S).unwrap();
        assert!(line.contains("28 GB more") && line.contains("RAM 32 GB") && line.contains("page file 10 GB"), "{line}");
        assert!(line.contains("up to 32 GB") && line.contains("System managed size"), "{line}");
        // The same PC with a page file of 32 GB, and the test PC of 64 GB with one of 60.
        assert_eq!(warning(50 * GIB, 64 * GIB, ram, WANTED_S), None);
        assert_eq!(warning(100 * GIB, 124 * GIB, 64 * GIB, WANTED_X), None);
        // Series X asks for more.
        assert!(warning(36 * GIB, 64 * GIB, ram, WANTED_X).is_some());
        assert_eq!(warning(36 * GIB, 64 * GIB, ram, WANTED_S), None);
    }
}
