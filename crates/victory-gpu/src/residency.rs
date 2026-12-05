//! Host-memory admission for speculative texture work and reusable upload storage, and the
//! placement ledger: which heap class the API reports for the host buffers the layer creates, and
//! which copies had to stay in system memory.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
static PRESSURED: AtomicBool = AtomicBool::new(false);
static HEADROOM: AtomicU64 = AtomicU64::new(u64::MAX);

pub(crate) fn memory_status() -> Option<MEMORYSTATUSEX> {
    // SAFETY: `status` is zeroed with `dwLength` set to its exact struct size.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: `status` has valid `dwLength` and outlives the call.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) } != 0;
    // The free RAM the memory bench tells (`crate::host::FREE_RAM_SAID`).
    #[cfg(test)]
    if let Some(said) = crate::host::FREE_RAM_SAID
        .load(Ordering::Relaxed)
        .checked_sub(1)
    {
        status.ullAvailPhys = said;
    }
    ok.then_some(status)
}

/// What is left to commit, as the layer's decisions count it: what is left
/// under the system's commit limit now, plus what its pagefiles may still
/// grow by ([`commit_growth`]). The memory guard (`crate::memguard`) counts
/// the same.
pub(crate) fn available_commit(status: &MEMORYSTATUSEX) -> u64 {
    status.ullAvailPageFile.saturating_add(commit_growth(status))
}

/// Immediate commit plus up to 1536 MiB of growable system-managed pagefile
/// headroom, shared by `memguard` and commit-floor checks.
pub(crate) fn effective_free_commit(status: &MEMORYSTATUSEX) -> u64 {
    status.ullAvailPageFile.saturating_add(commit_growth(status).min(1536 * MIB))
}

/// A possible future pagefile expansion is not usable memory for a driver
/// compile now. On constrained hosts use the same current commit headroom
/// as memguard; otherwise texture admission can consume its entire reserve.
fn admission_commit(current: u64, projected: u64, limited: bool) -> u64 {
    if limited { current } else { projected.max(current) }
}

fn commit_for_admission(status: &MEMORYSTATUSEX) -> u64 {
    admission_commit(status.ullAvailPageFile, available_commit(status), limited_host_ram())
}

/// How much more the system's commit limit can grow: Windows grows a
/// system-managed pagefile (the default) when commit reaches the limit, up to
/// three times the RAM (at least 4 GB) and an eighth of its volume, and a
/// custom one up to its maximum. Counting only the limit of the moment, the
/// layer declared "host memory pressure" with 0.9 GB left to commit while 23
/// GB of RAM was free (RTX 5070 Ti PC, 61.6 GB RAM, a 7.9 GB system-managed
/// pagefile that Windows grew to 13 GB in the same run), and then held
/// texture uploads to 16 MB a frame (textures late) and swept
/// every 1.5 s (stutter). What a pagefile can still grow by is also held to
/// the free space of its volume, less 8 GB. Read from `HKLM\SYSTEM\
/// CurrentControlSet\Control\Session Manager\Memory Management\PagingFiles`;
/// the free space is looked at again every 5 s.
/// `VICTORY_COMMIT_GROWTH=0`: the limit of the moment alone, as before.
pub(crate) fn commit_growth(status: &MEMORYSTATUSEX) -> u64 {
    static OFF: OnceLock<bool> = OnceLock::new();
    if *OFF.get_or_init(|| std::env::var_os("VICTORY_COMMIT_GROWTH").is_some_and(|v| v == "0")) {
        return 0;
    }
    static FILES: OnceLock<Vec<Pagefile>> = OnceLock::new();
    let files = FILES.get_or_init(|| {
        let files = pagefiles();
        let said: Vec<String> = files
            .iter()
            .map(|f| match f.max_mb {
                Some(mb) => format!("{} up to {mb} MB", f.root),
                None => format!("{} system-managed", f.root),
            })
            .collect();
        tracing::info!(
            pagefiles = ?said,
            commit_limit_mib = status.ullTotalPageFile >> 20,
            "pagefiles: commit can grow beyond the limit of the moment (VICTORY_COMMIT_GROWTH=0: not counted)"
        );
        files
    });
    if files.is_empty() {
        return 0;
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    static GROWTH: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::coarse_ms();
    let next = NEXT.load(Ordering::Relaxed);
    if now >= next && NEXT.compare_exchange(next, now.saturating_add(5000), Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        // The pagefiles' size now: the commit limit less the RAM (near enough).
        let size_now = status.ullTotalPageFile.saturating_sub(status.ullTotalPhys);
        let mut most = 0u64;
        let mut room = 0u64;
        let mut roots: Vec<&str> = Vec::new();
        for file in files {
            let Some((total, free)) = volume_space(&file.root) else { continue };
            most = most.saturating_add(match file.max_mb {
                Some(mb) => mb.saturating_mul(MIB),
                None => 3u64.saturating_mul(status.ullTotalPhys).max(4 * GIB).min(total / 8),
            });
            if !roots.contains(&file.root.as_str()) {
                roots.push(&file.root);
                room = room.saturating_add(free.saturating_sub(8 * GIB));
            }
        }
        GROWTH.store(most.saturating_sub(size_now).min(room), Ordering::Relaxed);
    }
    GROWTH.load(Ordering::Relaxed)
}

/// A pagefile of the system's: its volume (`C:\`) and its largest size in MB
/// (`None`: system-managed).
struct Pagefile {
    root: String,
    max_mb: Option<u64>,
}

/// The system's pagefiles, from the registry (empty if it cannot be read).
fn pagefiles() -> Vec<Pagefile> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_MULTI_SZ, RegGetValueW};
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let key = wide(r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management");
    let value = wide("PagingFiles");
    let mut bytes = 0u32;
    // SAFETY: a size query, then the read into a buffer of that size.
    let sized = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_MULTI_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut bytes,
        )
    };
    if sized != 0 || bytes == 0 {
        return Vec::new();
    }
    let mut buffer = vec![0u16; (bytes as usize).div_ceil(2)];
    // SAFETY: as above; the buffer holds `bytes` bytes.
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_MULTI_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if read != 0 {
        return Vec::new();
    }
    let system_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    let len = (bytes as usize / 2).min(buffer.len());
    String::from_utf16_lossy(&buffer[..len]).split('\0').filter_map(|entry| parse_pagefile(entry, &system_drive)).collect()
}

/// One `PagingFiles` entry: `<path> [<initial MB> <max MB>]`. No sizes, or a
/// maximum of 0: system-managed; `?:\pagefile.sys`: managed automatically,
/// on the system drive.
fn parse_pagefile(entry: &str, system_drive: &str) -> Option<Pagefile> {
    let mut parts = entry.split_whitespace();
    let path = parts.next()?;
    let drive = path.get(..2).filter(|d| d.ends_with(':'))?;
    let drive = if drive.starts_with('?') { system_drive.get(..2)? } else { drive };
    let sizes: Vec<u64> = parts.filter_map(|p| p.parse().ok()).collect();
    let max_mb = match sizes.as_slice() {
        [_, max] if *max > 0 => Some(*max),
        _ => None,
    };
    Some(Pagefile { root: format!(r"{}\", drive.to_ascii_uppercase()), max_mb })
}

/// A volume's size and its free space, in bytes.
fn volume_space(root: &str) -> Option<(u64, u64)> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = root.encode_utf16().chain([0]).collect();
    let (mut free, mut total, mut total_free) = (0u64, 0u64, 0u64);
    // SAFETY: a path and three out-values of ours.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free) } != 0;
    ok.then_some((total, free))
}

// The texture sweep may run for seconds inside a single submitted frame.
static NEXT_COMMIT_SAMPLE: AtomicU64 = AtomicU64::new(0);
static AVAILABLE_COMMIT: AtomicU64 = AtomicU64::new(u64::MAX);
static RETRY_UPLOAD_AT: AtomicU64 = AtomicU64::new(0);

pub(crate) fn allocation_error(error: &windows::core::Error) {
    if error.code() == windows::Win32::Foundation::E_OUTOFMEMORY {
        RETRY_UPLOAD_AT.fetch_max(crate::host::coarse_ms().saturating_add(500), Ordering::Relaxed);
        crate::pool::release_spares_under_pressure();
        crate::tiles::reclaim_spare_heaps();
    }
}

thread_local! {
    static STAGING_DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn note_staging_deferred() {
    STAGING_DEFERRED.set(true);
}

pub(crate) fn take_staging_deferred() -> bool {
    STAGING_DEFERRED.replace(false)
}

pub(crate) fn upload_refused() -> bool {
    crate::host::coarse_ms() < RETRY_UPLOAD_AT.load(Ordering::Relaxed)
}

fn sample_commit(now: u64) -> u64 {
    let next = NEXT_COMMIT_SAMPLE.load(Ordering::Relaxed);
    if now >= next
        && NEXT_COMMIT_SAMPLE
            .compare_exchange(next, now.saturating_add(32), Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        && let Some(status) = memory_status()
    {
        AVAILABLE_COMMIT.store(commit_for_admission(&status), Ordering::Relaxed);
    }
    AVAILABLE_COMMIT.load(Ordering::Relaxed)
}

/// Whether the shared GPU memory budget is under 10 GiB (7.2 GB on a
/// 16 GB PC) and card memory can be mapped by the CPU. Then windows and sends
/// default to card memory (`VICTORY_WINDOWS_BAR_MB=4096`, `VICTORY_SEND_BAR=1`).
pub(crate) fn shared_is_small() -> bool {
    static SMALL: OnceLock<bool> = OnceLock::new();
    *SMALL.get_or_init(|| {
        let Some(host) = crate::host::host() else { return false };
        let small = host.video_memory().is_some_and(|[_, _, budget, _]| small_budget(budget)) && host.mapped_card_memory();
        if small {
            tracing::info!("small shared GPU memory budget: windows go to card memory (VICTORY_WINDOWS_BAR_MB=0 to opt out; sends stay in PC memory unless VICTORY_SEND_BAR=1)");
        }
        small
    })
}

fn small_budget(budget: u64) -> bool {
    budget != 0 && budget < 10 * GIB
}

fn has_upload_reserve(commit: u64, bake: bool) -> bool {
    // Keep a protective floor against Rust/game OOM aborts without starving
    // bindless world textures or one-shot ped decoration bakes when steady-state
    // commit headroom sits in the 1-4 GiB range on 32 GiB hosts.
    commit >= if bake { 256 * MIB } else { 512 * MIB }
}

fn has_growth_reserve(commit: u64, bake: bool) -> bool {
    // Growing a fresh 64 MiB upload block for speculative bindless prefetch
    // requires more headroom than reusing slices already committed inside the
    // staging pool.
    commit >= if bake { 256 * MIB } else { 1024 * MIB }
}

/// Leave commit for game allocations and submissions already in flight while
/// still letting bindless textures and one-shot material bakes upload.
pub(crate) fn admit_texture_pass(bake: bool) -> bool {
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    has_upload_reserve(sample_commit(now), bake)
}

/// Whether the staging allocator may commit a brand-new OS upload buffer
/// (reusing existing free ranges in already-committed pool blocks stays open
/// whenever `admit_texture_pass` is true).
pub(crate) fn allow_staging_growth(bake: bool) -> bool {
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    has_growth_reserve(sample_commit(now), bake)
}

/// The budgets of a smaller PC: with 32 GiB of RAM or less, or forced with
/// `VICTORY_RESIDENCY_LIMITED=1` (`=0` forces them off).
pub(crate) fn limited_host_ram() -> bool {
    static LIMITED: OnceLock<bool> = OnceLock::new();
    *LIMITED.get_or_init(|| {
        let forced = std::env::var("VICTORY_RESIDENCY_LIMITED").ok();
        let limited = match forced.as_deref() {
            Some("1") => true,
            Some("0") => false,
            _ => memory_status().is_some_and(|s| s.ullTotalPhys <= 32 * GIB),
        };
        if forced.is_some() {
            tracing::info!(limited, "host-memory budgets of a smaller PC (VICTORY_RESIDENCY_LIMITED)");
        }
        limited
    })
}

/// PCs with under 24 GiB of RAM. Windows lets a card share at most half the
/// RAM, and the L0 caches of ours — the pools of upload and shared buffers,
/// the submission send spares, the buffers made ahead — add up past what is
/// left over for the game there: a 16 GB PC reached the 8 GiB shared cap in
/// ~95 s of world load and died on a host command list (`0x8007000E`,
/// issue #1520; the launcher's auto cap for them, 85a529b, was lost when the
/// script became a shim). Every default sized by this keeps its switch, and
/// an explicit switch decides as before. RAM that cannot be read is not
/// small: nothing is scaled then, as the launcher did before.
pub(crate) fn small_host_ram() -> bool {
    static SMALL: OnceLock<bool> = OnceLock::new();
    *SMALL.get_or_init(|| memory_status().is_some_and(|s| s.ullTotalPhys < 24 * GIB))
}

/// The default of a switch whose size follows [`small_host_ram`]: the value
/// read decides when given, else the small host's value or the large one's.
pub(crate) fn scaled_default(found: Option<u64>, small: u64, large: u64) -> u64 {
    // The speculative L0 pools compete with compiler commit on 32 GiB too.
    // Apply the small cache sizes without changing placement of live resources.
    scaled_default_with(limited_host_ram(), found, small, large)
}

/// [`scaled_default`] with the host size a parameter, so a test can replay it.
fn scaled_default_with(small_ram: bool, found: Option<u64>, small: u64, large: u64) -> u64 {
    found.unwrap_or(if small_ram { small } else { large })
}

fn next_pressure(was: bool, physical: u64, commit: u64) -> bool {
    if was {
        physical < 5 * GIB || commit < 6 * GIB
    } else {
        physical <= 3 * GIB || commit <= 4 * GIB
    }
}

/// When [`refresh`] last looked (`crate::host::coarse_ms`; 0: not yet).
static LOOKED: AtomicU64 = AtomicU64::new(0);

/// The look at the PC's memory while nothing is submitted. [`refresh`] is made by the
/// submissions' sweep, and where the world loads the title can go a long while without a
/// submission, because nothing looked while the process kept committing memory.
/// A thread of its own makes the hand-back's look ([`trim::look`]) once a second
/// whenever the sweep has not for two. It only looks: what is handed back, and when, is
/// decided there as before.
#[cfg(not(test))]
fn watch_while_idle() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new().name("victory-memory-watch".into()).spawn(|| {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                let now = crate::host::coarse_ms();
                if now.saturating_sub(LOOKED.load(Ordering::Relaxed)) < 2_000 {
                    continue;
                }
                if let Some(status) = memory_status() {
                    let was = pressured();
                    let pressure = next_pressure(was, status.ullAvailPhys, available_commit(&status));
                    if pressure != was {
                        PRESSURED.store(pressure, Ordering::Relaxed);
                    }
                    if pressure || critical_commit() {
                        crate::pool::release_spares_under_pressure();
                        crate::tiles::reclaim_spare_heaps();
                    }
                    trim::look(status.ullAvailPhys, status.ullTotalPhys);
                }
            }
        });
        if let Err(error) = spawned {
            tracing::warn!(target: "victory_gpu::memory", %error, "no thread to look at the PC's memory while nothing is submitted");
        }
    });
}

/// Called by the once-per-second submission sweep. A failed sample keeps the last good state.
pub(crate) fn refresh() {
    LOOKED.store(crate::host::coarse_ms().max(1), Ordering::Relaxed);
    #[cfg(not(test))]
    watch_while_idle();
    let Some(status) = memory_status() else { return };
    let (physical, commit) = (status.ullAvailPhys, commit_for_admission(&status));
    HEADROOM.store(physical.min(commit), Ordering::Relaxed);
    trim::look(physical, status.ullTotalPhys);
    cache_files::look();
    // Opt-in census of PC memory shared with the card every five seconds (`VICTORY_SHARED_CENSUS=1`).
    if let Some([_, _, budget, used]) = crate::host::host().and_then(|h| h.video_memory()) {
        crate::census::say(used, budget);
    }
    let was = pressured();
    // `commit_for_admission` keeps upload staging conservative on `<= 32 GiB` hosts
    // (`ullAvailPageFile` alone), whereas host memory pressure must count expandable
    // system-managed pagefiles so temporary commit-limit dips do not stall texture
    // catchup and pipeline waits while gigabytes of RAM and pagefile growth remain.
    let pressure = next_pressure(was, physical, available_commit(&status));
    if pressure != was {
        PRESSURED.store(pressure, Ordering::Relaxed);
        if pressure {
            let (private, shared) = where_memory_is();
            tracing::warn!(
                pid = std::process::id(),
                frame = crate::frame::current(),
                physical_free_mib = physical >> 20,
                available_commit_mib = commit >> 20,
                buffer_mirror_span_mib = crate::shadow::live_span_bytes() >> 20,
                texture_staging_mib = crate::texture::live_staging_bytes() >> 20,
                spare_scratch_mib = crate::host::ALIVE[4].load(Ordering::Relaxed) >> 20,
                game_filled_gpu_texture_mib = crate::resource::KINDS[1].load(Ordering::Relaxed) >> 20,
                process_private_mib = private >> 20,
                card_shared_in_use_mib = shared >> 20,
                "host memory pressure: limiting texture prefetch and idle upload storage"
            );
            crate::pool::release_spares_under_pressure();
            crate::tiles::reclaim_spare_heaps();
        } else {
            tracing::info!(physical_free_mib = physical >> 20, available_commit_mib = commit >> 20, "host memory pressure cleared");
        }
    }
}

pub(crate) fn headroom() -> Option<u64> {
    let bytes = HEADROOM.load(Ordering::Relaxed);
    (bytes != u64::MAX).then_some(bytes)
}

/// The PC's memory free now, in bytes (0 if Windows does not say).
pub(crate) fn physical_free() -> u64 {
    memory_status().map_or(0, |s| s.ullAvailPhys)
}

pub(crate) fn pressured() -> bool {
    PRESSURED.load(Ordering::Relaxed)
}

/// The process's private bytes and the PC memory the card has in use for it (DXGI's
/// non-local group), for the memory lines.
pub(crate) fn where_memory_is() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    let shared = crate::host::host().and_then(|h| h.video_memory()).map_or(0, |[_, _, _, used]| used);
    (c.PagefileUsage as u64, shared)
}

/// Hard minimum working set granted via `VICTORY_MIN_WORKING_SET_MB` (bytes, 0 when unset).
static WORKING_SET_MIN: AtomicU64 = AtomicU64::new(0);

/// Opt-in (`VICTORY_MIN_WORKING_SET_MB`, unset or 0: none): asks Windows once when the
/// host device is created for a hard minimum working set (clamped to half physical RAM).
pub(crate) fn keep_working_set_minimum() {
    use windows_sys::Win32::System::Memory::{
        QUOTA_LIMITS_HARDWS_MAX_DISABLE, QUOTA_LIMITS_HARDWS_MIN_ENABLE, SetProcessWorkingSetSizeEx,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let Ok(text) = std::env::var("VICTORY_MIN_WORKING_SET_MB") else {
        return;
    };
    let Ok(asked) = text.trim().parse::<u64>() else {
        tracing::warn!(value = %text, "VICTORY_MIN_WORKING_SET_MB is not a number of MB: no minimum working set");
        return;
    };
    if asked == 0 {
        return;
    }
    let Some(total) = memory_status().map(|s| s.ullTotalPhys) else {
        return;
    };
    let Some((bytes, cut)) = working_set_minimum(asked, total) else {
        return;
    };
    // A hard minimum; the maximum stays soft (`total.max(bytes)` >= `bytes`).
    // SAFETY: our own process; sizes in bytes.
    let ok = unsafe {
        SetProcessWorkingSetSizeEx(
            GetCurrentProcess(),
            bytes as usize,
            total.max(bytes) as usize,
            QUOTA_LIMITS_HARDWS_MIN_ENABLE | QUOTA_LIMITS_HARDWS_MAX_DISABLE,
        )
    } != 0;
    if ok {
        WORKING_SET_MIN.store(bytes, Ordering::Relaxed);
        tracing::info!(
            mb = bytes >> 20,
            cut_to_half_the_memory = cut,
            "at least this much of the game is kept in the PC's memory (VICTORY_MIN_WORKING_SET_MB)"
        );
    } else {
        tracing::warn!(
            mb = bytes >> 20,
            error = %std::io::Error::last_os_error(),
            "Windows refused the minimum working set (VICTORY_MIN_WORKING_SET_MB): left as before"
        );
    }
}

/// The minimum working set to ask for, in bytes, for `asked_mb` MiB on a PC of `total`
/// bytes of physical memory, and whether it was clamped to half of physical memory.
fn working_set_minimum(asked_mb: u64, total: u64) -> Option<(u64, bool)> {
    let asked = asked_mb.saturating_mul(MIB);
    let most = total / 2;
    let bytes = asked.min(most);
    (bytes > 0).then_some((bytes, asked > most))
}

/// How long host copies of placed textures whose title memory is no longer
/// mapped may stay cached, when the PC's own memory is tight: 5 s below a
/// quarter of RAM (at most 16 GiB left), 1 s below 8 GiB. `None`: enough
/// host memory, keep the card's 10-minute rule.
///
/// The card's rule ([`crate::host::vram_keep_below`]) only looks at VRAM;
/// on a 64 GB host with 14 GB left it kept 12.8 GB of host textures, 5.2 GB
/// of them for title memory that was unmapped. Only unmapped copies are
/// taken, so mapped, hot textures keep the full cache.
/// `VICTORY_HOST_TEXTURE_SWEEP=0` restores the card-only rule.
pub(crate) fn host_texture_idle_ms() -> Option<u64> {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_HOST_TEXTURE_SWEEP").is_none_or(|v| v != "0")) {
        return None;
    }
    host_texture_idle_for(headroom()?, total_physical())
}

pub(crate) fn host_room_low() -> bool {
    host_texture_idle_ms().is_some()
}

fn total_physical() -> u64 {
    static TOTAL: OnceLock<u64> = OnceLock::new();
    *TOTAL.get_or_init(|| memory_status().map_or(0, |s| s.ullTotalPhys))
}

fn host_texture_idle_for(head: u64, total: u64) -> Option<u64> {
    if total == 0 {
        return None;
    }
    let line = (total / 4).min(16 * GIB);
    if head < 8 * GIB {
        Some(1_000)
    } else if head < line {
        Some(5_000)
    } else {
        None
    }
}

/// Reclaim optional storage before the compiler is starved of current
/// commit on limited hosts. This does not lower the compiler's safety floor.
fn critical_floor(limited: bool, compile_floor: u64) -> u64 {
    if limited { compile_floor.max(1536 * MIB) } else { 1536 * MIB }
}

/// True when commit is critically low or an allocation just failed with
/// `E_OUTOFMEMORY`, requiring emergency throttling.
pub(crate) fn critical_commit() -> bool {
    let now = crate::host::coarse_ms();
    now < RETRY_UPLOAD_AT.load(Ordering::Relaxed)
        || sample_commit(now) < critical_floor(limited_host_ram(), crate::memguard::floors().commit)
}

/// A soft per-frame admission limit. A single texture can cross it. The
/// queue retains unserved slots so they can be retried on later frames.
pub(crate) fn prefetch_limit(bytes: u64, pressure: bool, critical: bool, limited: bool, staging: u64) -> u64 {
    if critical {
        bytes.min(16 << 20)
    } else if pressure || (limited && staging >= GIB) {
        bytes.min(64 << 20)
    } else {
        bytes
    }
}

/// The process's cold memory is handed back to Windows when the PC runs short of memory, and
/// for the process's size.
///
/// **On unless turned off**, on every PC: `VICTORY_LOW_MEMORY=0` (`victory play
/// --keep-memory`) turns it off. A line given outright (`VICTORY_TRIM_MB`,
/// `VICTORY_TRIM_SET_MB`) is an ask of its own, also with it off; `VICTORY_TRIM=0` turns
/// everything off.
///
/// When the PC runs short: below `VICTORY_TRIM_MB` MB free, or unless that is given below a
/// tenth of the PC's memory, 3 GiB at least and 8 GiB at most. To avoid thrashing on brief
/// dips right at the line (e.g., 3,183 MB free against a 3,240 MB line), a non-emergency
/// low-memory trim requires 3 consecutive 1-second samples below the line and applies a
/// 512 MiB recovery hysteresis before re-arming (unless free memory drops 512 MiB deeper or
/// enters emergency `< line / 3`).
///
/// **For its size too** (`VICTORY_TRIM_SET_MB`; `auto` unless turned off): whenever the
/// process holds more than that in memory, whatever the PC has free, and then no sooner than
/// three minutes after the last time. `auto` is half of the PC's memory, 8 GiB at least and
/// 24 GiB at most (16 GiB on a 32 GiB PC, avoiding premature trims at 13 GiB while gigabytes
/// of RAM remain free).
///
/// **Non-blocking incremental trimming**: a single persistent background worker thread
/// (`victory-trim`) performs the trim so `trim::look` never blocks the submission sweep or
/// render thread, with an atomic in-flight guard that coalesces concurrent triggers. Instead
/// of calling monolithic `K32EmptyWorkingSet` — which holds the Windows kernel working-set
/// lock across the entire 8–13 GB working set for 700–1,280 ms and wipes the active working
/// set down to ~1.4 GB — the worker trims incrementally via 32 MiB `VirtualUnlock` chunks
/// with brief yields between chunks (clean file-mapped `MEM_MAPPED` pages first, then large
/// `MEM_PRIVATE` regions) and stops as soon as the working-set floor or free-RAM recovery
/// target is reached. Monolithic `K32EmptyWorkingSet` is retained strictly as a last-resort
/// fallback during genuine emergency OOM (`physical < line / 3`) when incremental trimming
/// could not recover `line / 2` free.
///
/// Cooldown is 90 s after a trim that freed at least 1 GiB, 180 s when it freed less than
/// 1 GiB (the memory is actively held), and 15 s in emergency low-memory conditions.
///
/// **Not while the display driver makes pipelines** ([`quiet`]): for its size the working set
/// is trimmed only when no pipeline has been made or loaded for a minute and none waits to be;
/// when the PC is short of memory, after ten seconds of that, or at once below a third of the
/// line.
mod trim {
    use super::{GIB, MIB};
    use std::sync::{Condvar, Mutex, OnceLock};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    /// Consecutive 1-second samples below `line` required before a non-emergency low-memory trim.
    pub(super) const SUSTAINED_SHORT_SAMPLES: u32 = 3;
    /// Free-RAM hysteresis margin (512 MiB) used both to stop an incremental low-memory trim
    /// once headroom recovers and to prevent re-triggering right at the threshold.
    pub(super) const HYSTERESIS_BYTES: u64 = 512 * MIB;
    /// Minimum active working-set floor preserved during non-emergency trims (4 GiB).
    pub(super) const SOFT_FLOOR_BYTES: u64 = 4 * GIB;
    /// Emergency floor kept during incremental emergency trims before falling back (2 GiB).
    pub(super) const EMERGENCY_FLOOR_BYTES: u64 = 2 * GIB;
    /// Chunk size per `VirtualUnlock` call so no single syscall holds the kernel working-set
    /// lock long enough to stall active render/title threads.
    const CHUNK_BYTES: usize = 64 << 20;
    /// Re-check working set / free RAM after this many bytes of unlocked virtual range.
    const CHECK_EVERY_BYTES: u64 = 256 << 20;
    /// Maximum wall-clock duration per incremental trim phase so a pass never stalls for
    /// 10+ seconds scanning multi-dozen-GiB virtual address spaces.
    const MAX_PHASE_DURATION: Duration = Duration::from_millis(400);
    /// Skip small regions (< 1 MiB mapped, < 4 MiB private) that are typically hot.
    const MIN_MAPPED_REGION: usize = 1 << 20;
    const MIN_PRIVATE_REGION: usize = 4 << 20;
    /// Minimum working set required before invoking last-resort `K32EmptyWorkingSet`, so
    /// shared-VRAM pressure does not repeatedly crush an already-small working set to ~1 GiB.
    const EMERGENCY_FALLBACK_MIN_WS: u64 = 4 * GIB;
    /// Normal / low-yield / size / emergency cooldowns in milliseconds.
    pub(super) const REST_NORMAL_MS: u64 = 90_000;
    pub(super) const REST_LOW_YIELD_MS: u64 = 180_000;
    pub(super) const REST_SIZE_MS: u64 = 180_000;
    pub(super) const REST_EMERGENCY_MS: u64 = 15_000;
    pub(super) const REST_EMERGENCY_LOW_YIELD_MS: u64 = 60_000;
    /// Yield threshold below which the longer cooldown applies (1 GiB).
    const LOW_YIELD_BYTES: u64 = GIB;

    /// Why a trim was triggered.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum TrimReason {
        /// Free physical RAM dropped below `line`.
        Short { line: u64, emergency: bool },
        /// Process working set exceeded `line`.
        Size { line: u64 },
    }

    /// Snapshot of inputs for a single queued trim job.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct TrimJob {
        reason: TrimReason,
        physical_before: u64,
        min_ws: u64,
    }

    /// Pure trigger / cooldown / hysteresis state machine (no OS calls) so every edge case is
    /// deterministically unit-testable.
    #[derive(Debug, Default)]
    pub(super) struct TrimGate {
        below_line_streak: u32,
        need_recovery: bool,
        last_end_ms: u64,
        last_gave_bytes: u64,
    }

    impl TrimGate {
        pub(super) const fn new() -> Self {
            Self {
                below_line_streak: 0,
                need_recovery: false,
                last_end_ms: 0,
                last_gave_bytes: 0,
            }
        }

        /// Record completion of a trim pass.
        pub(super) fn record_complete(&mut self, now_ms: u64, gave_bytes: u64, was_short: bool) {
            self.last_end_ms = now_ms.max(1);
            self.last_gave_bytes = gave_bytes;
            self.below_line_streak = 0;
            if was_short {
                self.need_recovery = true;
            }
        }

        /// Decide whether a new trim should be dispatched now.
        #[allow(clippy::too_many_arguments)]
        pub(super) fn evaluate(
            &mut self,
            now_ms: u64,
            physical: u64,
            ws: u64,
            min_ws: u64,
            quiet_ms: u64,
            short_line: Option<u64>,
            size_line: Option<u64>,
            busy: bool,
        ) -> Option<TrimReason> {
            // Update sustained-pressure streak and recovery hysteresis even while busy or in
            // cooldown so state stays accurate when the gate re-opens.
            let mut short_reason = None;
            if let Some(line) = short_line {
                if physical >= line.saturating_add(HYSTERESIS_BYTES) {
                    self.need_recovery = false;
                }
                if physical < line {
                    self.below_line_streak = self.below_line_streak.saturating_add(1);
                    let emergency = physical < line / 3;
                    let deep_short = physical < line.saturating_sub(HYSTERESIS_BYTES);
                    let hysteresis_ok = !self.need_recovery || deep_short || emergency;
                    let sustained_ok = emergency || self.below_line_streak >= SUSTAINED_SHORT_SAMPLES;
                    let quiet_ok = emergency || quiet_ms >= 10_000;
                    if hysteresis_ok && sustained_ok && quiet_ok {
                        short_reason = Some(TrimReason::Short { line, emergency });
                    }
                } else {
                    self.below_line_streak = 0;
                }
            } else {
                self.below_line_streak = 0;
                self.need_recovery = false;
            }

            if busy || (min_ws > 0 && ws <= min_ws) {
                return None;
            }

            let reason = if let Some(r) = short_reason {
                r
            } else if quiet_ms >= 60_000 {
                // 1 GiB hysteresis above `min_ws` stops repeated trims right at the floor.
                let floor = if min_ws > 0 { min_ws.saturating_add(GIB) } else { 0 };
                let line = size_line.map(|s| s.max(floor)).filter(|line| ws >= *line)?;
                TrimReason::Size { line }
            } else {
                return None;
            };

            let wait = match reason {
                TrimReason::Short { emergency: true, .. } => {
                    if self.last_end_ms != 0 && self.last_gave_bytes < LOW_YIELD_BYTES {
                        REST_EMERGENCY_LOW_YIELD_MS
                    } else {
                        REST_EMERGENCY_MS
                    }
                }
                TrimReason::Short { emergency: false, .. } => rest(self.last_gave_bytes),
                TrimReason::Size { .. } => rest(self.last_gave_bytes).max(REST_SIZE_MS),
            };
            if self.last_end_ms != 0 && now_ms.saturating_sub(self.last_end_ms) < wait {
                return None;
            }

            // Reset streak once dispatched so a subsequent cycle must re-confirm pressure.
            self.below_line_streak = 0;
            Some(reason)
        }
    }

    static BUSY: AtomicBool = AtomicBool::new(false);
    static GATE: Mutex<TrimGate> = Mutex::new(TrimGate::new());

    /// Persistent background worker mailbox (single thread, coalesced non-blocking dispatch).
    struct TrimWorker {
        job: Mutex<Option<TrimJob>>,
        wake: Condvar,
    }

    impl TrimWorker {
        fn new() -> Self {
            Self { job: Mutex::new(None), wake: Condvar::new() }
        }
    }

    /// The line in bytes under which memory is short on a PC of `total` bytes; `None`: off.
    pub(super) fn line(total: u64, off: bool, mb: Option<u64>) -> Option<u64> {
        if off {
            return None;
        }
        Some(mb.map_or((total / 10).clamp(3 * GIB, 8 * GIB), |mb| mb * MIB))
    }

    /// The size in bytes over which the process's memory is handed back whatever the PC has
    /// free, on a PC of `total` bytes: a number of MB, or `auto` (half of the PC's memory,
    /// 8 GiB at least and 24 GiB at most). `None`: not for its size.
    pub(super) fn set_line(total: u64, off: bool, spec: Option<&str>) -> Option<u64> {
        match spec.map(str::trim) {
            _ if off => None,
            None | Some("") | Some("0") => None,
            Some("auto") => Some((total / 2).clamp(8 * GIB, 24 * GIB)),
            Some(v) => v.parse::<u64>().ok().filter(|mb| *mb > 0).map(|mb| mb * MIB),
        }
    }

    /// Whether the hand-backs are on (`VICTORY_LOW_MEMORY`): unless it is `0`.
    pub(super) fn handing_back(spec: Option<&str>) -> bool {
        spec.map(str::trim) != Some("0")
    }

    /// The two lines of a PC of `total` bytes: free memory under which, and the process's
    /// size over which. `on`: the hand-backs are on ([`handing_back`]); `mb` and `set`:
    /// lines given outright, which hold with them off too; `off`: nothing at all.
    pub(super) fn lines(total: u64, on: bool, off: bool, mb: Option<u64>, set: Option<&str>) -> (Option<u64>, Option<u64>) {
        let short = if on || mb.is_some() { line(total, off, mb) } else { None };
        let size = match set {
            Some(spec) => set_line(total, off, Some(spec)),
            None if on => set_line(total, off, Some("auto")),
            None => None,
        };
        (short, size)
    }

    /// How long after a trim that gave back `gave` bytes the next may come, ms.
    pub(super) fn rest(gave: u64) -> u64 {
        if gave < LOW_YIELD_BYTES { REST_LOW_YIELD_MS } else { REST_NORMAL_MS }
    }

    /// Target working-set floor (bytes) that incremental trimming stops at so we never strip
    /// the process's active working set down to ~1.4 GB and trigger immediate page-fault storms.
    pub(super) fn target_working_set(ws: u64, min_ws: u64, reason: TrimReason) -> u64 {
        let floor = match reason {
            TrimReason::Size { line } => (line / 4 * 3).max(SOFT_FLOOR_BYTES),
            TrimReason::Short { emergency: false, .. } => (ws / 2).max(SOFT_FLOOR_BYTES),
            TrimReason::Short { emergency: true, .. } => EMERGENCY_FLOOR_BYTES,
        };
        floor.max(min_ws).min(ws)
    }

    /// Free physical RAM target (bytes) at which a low-memory trim has recovered enough headroom
    /// and can stop early (`None` for size-based trims).
    pub(super) fn recovery_free_target(reason: TrimReason) -> Option<u64> {
        match reason {
            TrimReason::Short { line, emergency: false } => Some(line.saturating_add(HYSTERESIS_BYTES)),
            TrimReason::Short { line, emergency: true } => Some(line),
            TrimReason::Size { .. } => None,
        }
    }

    /// Whether the incremental trim has met its goal and should stop early.
    pub(super) fn trim_goal_met(ws: u64, free: u64, target_ws: u64, recovery_free: Option<u64>) -> bool {
        ws <= target_ws || recovery_free.is_some_and(|goal| free >= goal)
    }

    /// The two lines here, as the switches give them (read once, and said once).
    fn asked(total: u64) -> (Option<u64>, Option<u64>) {
        static ASKED: OnceLock<(bool, Option<u64>, Option<String>, Option<String>)> = OnceLock::new();
        static SAID: AtomicBool = AtomicBool::new(false);
        let (off, mb, set, low) = ASKED.get_or_init(|| {
            (
                std::env::var_os("VICTORY_TRIM").is_some_and(|v| v == "0"),
                std::env::var("VICTORY_TRIM_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()),
                std::env::var("VICTORY_TRIM_SET_MB").ok(),
                std::env::var("VICTORY_LOW_MEMORY").ok(),
            )
        });
        let on = handing_back(low.as_deref());
        let lines = lines(total, on, *off, *mb, set.as_deref());
        if total != 0 && !SAID.swap(true, Ordering::Relaxed) {
            tracing::info!(
                target: "victory_gpu::memory",
                "handing the process's untouched memory back to Windows is {} ({}; the PC has {} MB installed): it is handed back {}",
                if on { "on" } else { "off" },
                if on { "the default; victory play --keep-memory turns it off" } else { "turned off: --keep-memory or VICTORY_LOW_MEMORY=0" },
                total / MIB,
                match lines {
                    (None, None) => "never".to_owned(),
                    (short, size) => format!(
                        "{}{}",
                        short.map_or(String::new(), |l| format!("below {} MB free", l / MIB)),
                        size.map_or(String::new(), |l| format!("{}above {} MB held", if short.is_some() { ", and " } else { "" }, l / MIB)),
                    ),
                }
            );
        }
        lines
    }

    fn working_set() -> u64 {
        use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
        // SAFETY: our own process and a sized structure.
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
        c.WorkingSetSize as u64
    }

    /// Incrementally unlock regions of `target_type` (`MEM_MAPPED` or `MEM_PRIVATE`) at least
    /// `min_region` bytes in `CHUNK_BYTES` pieces, yielding briefly between chunks and stopping
    /// early as soon as `trim_goal_met` returns true.
    fn trim_regions(
        target_type: u32,
        min_region: usize,
        target_ws: u64,
        recovery_free: Option<u64>,
        deadline: std::time::Instant,
    ) -> bool {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery, VirtualUnlock,
        };
        let mut at: usize = 0;
        let mut since_check: u64 = 0;
        // SAFETY: querying our own address space and calling `VirtualUnlock` on unlocked
        // committed pages, which per Windows documentation releases them from the working set
        // without altering their contents.
        unsafe {
            let mut info: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            while VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) != 0 {
                let (base, size) = (info.BaseAddress as usize, info.RegionSize);
                let accessible = (info.Protect & (PAGE_GUARD | PAGE_NOACCESS)) == 0 && info.Protect != 0;
                if info.State == MEM_COMMIT && info.Type == target_type && size >= min_region && accessible {
                    let mut piece = base;
                    let end = base.saturating_add(size);
                    while piece < end {
                        let len = (end - piece).min(CHUNK_BYTES);
                        VirtualUnlock(piece as *mut _, len);
                        piece = piece.saturating_add(len);
                        since_check = since_check.saturating_add(len as u64);
                        std::thread::yield_now();
                        if since_check >= CHECK_EVERY_BYTES {
                            since_check = 0;
                            if trim_goal_met(working_set(), super::physical_free(), target_ws, recovery_free) {
                                return true;
                            }
                            if std::time::Instant::now() >= deadline {
                                return false;
                            }
                        }
                    }
                    if std::time::Instant::now() >= deadline {
                        break;
                    }
                }
                let Some(next) = base.checked_add(size.max(0x1000)) else { break };
                at = next;
            }
        }
        trim_goal_met(working_set(), super::physical_free(), target_ws, recovery_free)
    }

    fn run_trim_job(job: TrimJob) {
        use windows_sys::Win32::System::Memory::{MEM_MAPPED, MEM_PRIVATE};
        use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        let began = std::time::Instant::now();
        // Release idle GPU/PC spare blocks first so committed 64 MiB D3D12 heaps
        // return to Windows before incremental/emergency working-set trimming runs.
        crate::pool::release_spares_under_pressure();
        crate::tiles::reclaim_spare_heaps();
        let ws_before = working_set();
        let target_ws = target_working_set(ws_before, job.min_ws, job.reason);
        let recovery_free = recovery_free_target(job.reason);

        // Phase 1: clean file-mapped regions (e.g., driver shader caches) — free RAM immediately
        // with zero pagefile writes.
        let mut met = trim_goal_met(ws_before, super::physical_free(), target_ws, recovery_free);
        if !met {
            let deadline = std::time::Instant::now() + MAX_PHASE_DURATION;
            met = trim_regions(MEM_MAPPED, MIN_MAPPED_REGION, target_ws, recovery_free, deadline);
        }
        // Phase 2: large private regions if still above target / still short of RAM.
        if !met {
            let deadline = std::time::Instant::now() + MAX_PHASE_DURATION;
            let _ = trim_regions(MEM_PRIVATE, MIN_PRIVATE_REGION, target_ws, recovery_free, deadline);
        }

        // Phase 3: last-resort emergency fallback only when critically short of RAM (< line / 3),
        // incremental trimming could not recover `line / 2` free, and the working set is still
        // large enough (> 4 GiB) that emptying it meaningfully frees RAM rather than thrashing.
        let mut used_fallback = false;
        let mut fallback_ok = true;
        if let TrimReason::Short { line, emergency: true } = job.reason
            && super::physical_free() < line / 2
            && working_set() > EMERGENCY_FALLBACK_MIN_WS.max(job.min_ws)
        {
            used_fallback = true;
            // SAFETY: our own process; emergency fallback to prevent imminent OOM.
            fallback_ok = unsafe { K32EmptyWorkingSet(GetCurrentProcess()) } != 0;
        }

        let took = began.elapsed().as_millis();
        let ws_after = working_set();
        let free = super::physical_free();
        let (private, shared) = super::where_memory_is();
        let gave = free.saturating_sub(job.physical_before);
        let why = match job.reason {
            TrimReason::Short { line, emergency } => format!(
                "the PC ran {}short of memory ({} MB free, under the line of {} MB)",
                if emergency { "critically " } else { "" },
                job.physical_before / MIB,
                line / MIB
            ),
            TrimReason::Size { line } => format!(
                "the process held {} MB, over the line of {} MB (play --keep-memory: left with it)",
                ws_before / MIB,
                line / MIB
            ),
        };
        let mode = if used_fallback { "emergency full trim" } else { "incremental trim" };
        tracing::warn!(
            target: "victory_gpu::memory",
            "{why}: the process's memory it does not touch was handed back in {took} ms ({mode}; VICTORY_TRIM=0: not done): \
             {} -> {} MB in the working set (target {} MB), {} MB free now{}; {} MB private, {} MB of the PC's memory shared with the card in use",
            ws_before / MIB,
            ws_after / MIB,
            target_ws / MIB,
            free / MIB,
            if fallback_ok { "" } else { "; Windows refused" },
            private / MIB,
            shared / MIB
        );
        let now_ms = crate::host::coarse_ms().max(1);
        let was_short = matches!(job.reason, TrimReason::Short { .. });
        GATE.lock().unwrap_or_else(|e| e.into_inner()).record_complete(now_ms, gave, was_short);
        BUSY.store(false, Ordering::Release);
    }

    fn worker() -> Option<&'static TrimWorker> {
        static WORKER: OnceLock<Option<&'static TrimWorker>> = OnceLock::new();
        *WORKER.get_or_init(|| {
            // Leak one small `TrimWorker` so the persistent background thread can hold a
            // `&'static TrimWorker` without `Arc` overhead or drop-order issues on exit.
            let w: &'static TrimWorker = Box::leak(Box::new(TrimWorker::new()));
            let spawned = std::thread::Builder::new().name("victory-trim".into()).spawn(move || loop {
                let job = {
                    let mut guard = w.job.lock().unwrap_or_else(|e| e.into_inner());
                    while guard.is_none() {
                        guard = w.wake.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                    guard.take()
                };
                if let Some(job) = job {
                    run_trim_job(job);
                }
            });
            match spawned {
                Ok(_) => Some(w),
                Err(error) => {
                    tracing::warn!(target: "victory_gpu::memory", %error, "no background thread for working-set trimming");
                    None
                }
            }
        })
    }

    /// Asked once a second with the PC's free and whole memory. Always non-blocking.
    pub(super) fn look(physical: u64, total: u64) {
        let (line, set) = asked(total);
        if line.is_none() && set.is_none() {
            return;
        }
        let min_ws = super::WORKING_SET_MIN.load(Ordering::Relaxed);
        let ws = working_set();
        let quiet = super::quiet();
        let now = crate::host::coarse_ms();
        let busy = BUSY.load(Ordering::Acquire);
        let reason = GATE.lock().unwrap_or_else(|e| e.into_inner()).evaluate(
            now,
            physical,
            ws,
            min_ws,
            quiet,
            line,
            set,
            busy,
        );
        let Some(reason) = reason else {
            return;
        };
        if BUSY.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return;
        }
        let Some(w) = worker() else {
            BUSY.store(false, Ordering::Release);
            return;
        };
        {
            let mut guard = w.job.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(TrimJob { reason, physical_before: physical, min_ws });
        }
        w.wake.notify_one();
    }
}

// --- Where the copies went -------------------------------------------------
//
// The admission rules above decide how much host memory the layer may take. What the copy
// machinery (shadow.rs) and the host buffer creators (host.rs) then do is recorded here: the heap
// class the API reports for every host buffer made, and the copies that had to stay in system
// memory because no device-local side was available. This changes no behaviour; it is the ledger
// the separation work is measured with (`docs/memory-separation.md`).

use windows::Win32::Graphics::Direct3D12::{
    D3D12_CPU_PAGE_PROPERTY_WRITE_BACK, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_CUSTOM, D3D12_HEAP_TYPE_DEFAULT,
    D3D12_HEAP_TYPE_GPU_UPLOAD, D3D12_HEAP_TYPE_READBACK, D3D12_HEAP_TYPE_UPLOAD, D3D12_MEMORY_POOL_L0, ID3D12Resource,
};

/// The heap class the API reports for a host buffer, from
/// `ID3D12Resource::GetHeapProperties` (what the source asked for, before a driver's answer).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HeapClass {
    /// `DEFAULT`: GPU-owned, device-local memory as the system accounts it.
    DeviceLocal,
    /// `CUSTOM`/WRITE_BACK/L0: system memory the CPU maps and shaders reach.
    CpuVisible,
    /// `UPLOAD`: CPU-written staging.
    Staging,
    /// `READBACK`: GPU-to-CPU staging.
    Readback,
    /// `GPU_UPLOAD`: VRAM the CPU maps (resizable BAR).
    MappedVram,
    /// Anything else: the API answered differently than the creation site asked.
    Other,
}

const CLASSES: usize = 6;

impl HeapClass {
    fn index(self) -> usize {
        match self {
            HeapClass::DeviceLocal => 0,
            HeapClass::CpuVisible => 1,
            HeapClass::Staging => 2,
            HeapClass::Readback => 3,
            HeapClass::MappedVram => 4,
            HeapClass::Other => 5,
        }
    }
}

/// How long the display driver has been left alone, ms: since a host pipeline was last made or
/// loaded, 0 while one waits to be made. Asked once a second (the sweep), which is how fine it
/// is.
fn quiet() -> u64 {
    static SEEN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    let now = crate::host::coarse_ms().max(1);
    let made = crate::pipeline::made_so_far();
    if crate::pipeline::making() > 0 || SEEN[0].swap(made, Ordering::Relaxed) != made || SEEN[1].load(Ordering::Relaxed) == 0 {
        SEEN[1].store(now, Ordering::Relaxed);
        return 0;
    }
    now.saturating_sub(SEEN[1].load(Ordering::Relaxed))
}

/// The display driver's shader cache files can be taken out of the process's memory once the
/// driver has read them (`VICTORY_CACHE_FILES=1`; off unless asked for, see the end).
///
/// NVIDIA's driver keeps what it compiled in files of its own (`*.nvph`, in its `DXCache`
/// folder) and maps them whole into the process that uses them. For this title they are large:
/// one of 16 GB and one of 4 GB on the test PC, of 57 GB in that folder, because a pipeline
/// kept in the layer's own library is only a short record there and the compiled programs are
/// in the driver's files. Making the title's pipelines at the start reads most of them, and
/// what was read stays in the process's memory for the run: 13.1 GB of the 40 GB the process
/// held (10.1 of the 16 and 3.1 of the 4, by `QueryWorkingSetEx`), not touched again unless a
/// new pipeline is made.
///
/// They are pages of a file, unchanged: taken out of the working set they are free memory at
/// once (nothing is written anywhere), and a page the driver reads again comes back from
/// Windows' own cache of the file. So they are taken out a minute and a half after the first
/// sweep and every five minutes from then on (the driver reads more of them as pipelines are
/// made), on a thread of its own. The mappings are looked for above the title's own addresses
/// only (its page pool is slow to ask about, and none of this is there), by the name of the
/// file behind them. Other drivers' files are left alone: not measured.
///
/// Measured on 2026-11-29: a pass takes 0.8 to 1.0 s on its thread and the frames around it
/// are as without (three runs with a pass every 6 s, 111 passes: 6.7 and 7.2 ms from one frame
/// to the next, 41 and 62 frames over 50 ms; without, 7.2 to 7.3 ms and 47 to 48); in a run it
/// took 33,049 to 27,144 MB, in another 16,555 to 737 MB. It is off by default for one run of
/// the seven: its game stood still 7 s after its only pass, as pipelines were first bound, and
/// the title ended itself as it does after any long stall. That end is in 3 of 363 runs of
/// those two days, on builds without this too, and 111 passes went by without it; so most
/// likely chance, and not known. These are pages Windows takes first and for nothing when
/// memory runs short ([`trim`] does it for the whole process), so nothing is lost by waiting
/// for more runs.
mod cache_files {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    static BUSY: AtomicBool = AtomicBool::new(false);
    /// When the next pass is due (coarse ms; 0: the first sweep has not been).
    static NEXT: AtomicU64 = AtomicU64::new(0);
    /// After the first sweep, and between passes, ms (`VICTORY_CACHE_FILES_S=<first>,<every>`
    /// in seconds names others: a test).
    const FIRST: u64 = 90_000;
    const EVERY: u64 = 300_000;

    fn times() -> (u64, u64) {
        static TIMES: OnceLock<(u64, u64)> = OnceLock::new();
        *TIMES.get_or_init(|| {
            let asked = std::env::var("VICTORY_CACHE_FILES_S").ok();
            let mut parts = asked.iter().flat_map(|v| v.split(',')).map(|p| p.trim().parse::<u64>().ok());
            match (parts.next().flatten(), parts.next().flatten()) {
                (Some(first), Some(every)) if every >= 1 => (first * 1000, every * 1000),
                _ => (FIRST, EVERY),
            }
        })
    }
    /// Mappings smaller than this are not asked about.
    const SMALLEST: usize = 64 << 20;
    /// The title's memory lies below this, everything of the host's far above.
    const HOST_FROM: usize = 1 << 40;

    fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_CACHE_FILES").is_some_and(|v| v == "1"))
    }

    /// Whether a mapped file of that name is a shader cache of the display driver.
    pub(super) fn is_cache(name: &str) -> bool {
        name.rsplit(['\\', '/']).next().is_some_and(|file| file.len() > 5 && file.to_ascii_lowercase().ends_with(".nvph"))
    }

    /// Asked once a second.
    pub(super) fn look() {
        if !on() {
            return;
        }
        let now = crate::host::coarse_ms().max(1);
        let next = NEXT.load(Ordering::Relaxed);
        if next == 0 {
            NEXT.store(now + times().0, Ordering::Relaxed);
            // Said once, so that a log without a pass's line can be read: the pass was on and
            // never got its quiet minute, or it ran and found no file (said below), where
            // before both were silence (futurepro62, issue 39).
            tracing::info!(
                target: "victory_gpu::memory",
                "the display driver's shader cache files are taken out of the process's memory (VICTORY_CACHE_FILES=1): \
                 the first pass after {} s, and only once no pipeline has been made or loaded for 60 s",
                times().0 / 1000
            );
            return;
        }
        // (Not while the driver is at these files: see `trim`.)
        if now < next || super::quiet() < 60_000 || BUSY.swap(true, Ordering::Relaxed) {
            return;
        }
        NEXT.store(now + times().1, Ordering::Relaxed);
        let spawned = std::thread::Builder::new().name("victory-cache-files".into()).spawn(|| {
            pass();
            BUSY.store(false, Ordering::Relaxed);
        });
        if spawned.is_err() {
            BUSY.store(false, Ordering::Relaxed);
        }
    }

    fn working_set() -> u64 {
        use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
        // SAFETY: our own process and a sized structure.
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
        c.WorkingSetSize as u64
    }

    fn pass() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_MAPPED, MEMORY_BASIC_INFORMATION, VirtualQuery, VirtualUnlock};
        use windows_sys::Win32::System::ProcessStatus::K32GetMappedFileNameW;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let began = std::time::Instant::now();
        let before = working_set();
        let (mut files, mut bytes) = (0u32, 0u64);
        let mut at = HOST_FROM;
        // SAFETY: questions about our own address space, and for a mapping of
        // a cache file `VirtualUnlock` takes pages which are not locked out of the working set
        // (it changes nothing they hold; a page read again comes back).
        unsafe {
            let mut info: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            while VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) != 0 {
                let (base, size) = (info.BaseAddress as usize, info.RegionSize);
                if info.State == MEM_COMMIT && info.Type == MEM_MAPPED && size >= SMALLEST {
                    let mut name = [0u16; 520];
                    let n = K32GetMappedFileNameW(GetCurrentProcess(), base as *const _, name.as_mut_ptr(), name.len() as u32) as usize;
                    if n > 0 && is_cache(&String::from_utf16_lossy(&name[..n.min(name.len())])) {
                        files += 1;
                        bytes += size as u64;
                        // In pieces, so that no other thread's memory call waits long behind one.
                        let mut piece = base;
                        while piece < base + size {
                            let len = (base + size - piece).min(64 << 20);
                            VirtualUnlock(piece as *mut _, len);
                            piece += len;
                        }
                    }
                }
                let Some(next) = base.checked_add(size.max(0x1000)) else { break };
                at = next;
            }
        }
        if files > 0 {
            static SAID: AtomicU64 = AtomicU64::new(0);
            let after = working_set();
            // The first pass, and later ones that gave back a gigabyte or more.
            if SAID.fetch_add(1, Ordering::Relaxed) == 0 || before.saturating_sub(after) >= 1 << 30 {
                tracing::info!(
                    target: "victory_gpu::memory",
                    "the display driver's shader cache files ({files} mapped, {} MB) taken out of the process's memory in {} ms \
                     (VICTORY_CACHE_FILES=1): {} -> {} MB in the working set, {} MB of the PC's memory free now",
                    bytes >> 20,
                    began.elapsed().as_millis(),
                    before >> 20,
                    after >> 20,
                    super::physical_free() >> 20
                );
            }
        } else {
            // A pass that found none says so, once: without it a log could not tell this from
            // a pass that never ran.
            static NONE: AtomicBool = AtomicBool::new(false);
            if !NONE.swap(true, Ordering::Relaxed) {
                tracing::info!(
                    target: "victory_gpu::memory",
                    "the display driver's shader cache files: a pass ran and found none mapped in the process ({} ms; VICTORY_CACHE_FILES=1)",
                    began.elapsed().as_millis()
                );
            }
        }
    }
}

/// Buffers made since the start, as (count, bytes), by the class the API reports.
static MADE_BY_CLASS: [[AtomicU64; 2]; CLASSES] = [const { [const { AtomicU64::new(0) }; 2] }; CLASSES];

fn class_of_properties(props: &D3D12_HEAP_PROPERTIES) -> HeapClass {
    if props.Type == D3D12_HEAP_TYPE_DEFAULT {
        HeapClass::DeviceLocal
    } else if props.Type == D3D12_HEAP_TYPE_UPLOAD {
        HeapClass::Staging
    } else if props.Type == D3D12_HEAP_TYPE_READBACK {
        HeapClass::Readback
    } else if props.Type == D3D12_HEAP_TYPE_GPU_UPLOAD {
        HeapClass::MappedVram
    } else if props.Type == D3D12_HEAP_TYPE_CUSTOM
        && props.CPUPageProperty == D3D12_CPU_PAGE_PROPERTY_WRITE_BACK
        && props.MemoryPoolPreference == D3D12_MEMORY_POOL_L0
    {
        HeapClass::CpuVisible
    } else {
        HeapClass::Other
    }
}

/// The class of a host buffer, as the API reports it now.
pub(crate) fn class_of(resource: &ID3D12Resource) -> HeapClass {
    let mut props = D3D12_HEAP_PROPERTIES::default();
    // SAFETY: a live resource, and an out structure of the right type.
    match unsafe { resource.GetHeapProperties(Some(&raw mut props), None) } {
        Ok(()) => class_of_properties(&props),
        Err(_) => HeapClass::Other,
    }
}

/// A host buffer was created: count it by the class the API reports.
pub(crate) fn placed(resource: &ID3D12Resource, bytes: u64) {
    let [count, total] = &MADE_BY_CLASS[class_of(resource).index()];
    count.fetch_add(1, Ordering::Relaxed);
    total.fetch_add(bytes, Ordering::Relaxed);
}

/// Why a copy has no device-local side (see `shadow::card_admission` and
/// `shadow::window_admission`): the copy's GPU-visible side is system memory.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Fallback {
    /// The switch that makes device-local sides is off.
    SwitchOff,
    /// Too small, too big, or the path does not apply to it.
    NotEligible,
    /// The host compare machinery or the device is missing.
    HostUnavailable,
    /// The DXGI budget line refused it.
    Budget,
    /// The path's own byte cap refused it.
    Cap,
    /// D3D12 refused the allocation.
    AllocationFailed,
    /// A copy that is never given a device-local side by design (a view's own bytes).
    ViewCopy,
}

const FALLBACKS: usize = 7;

impl Fallback {
    fn index(self) -> usize {
        match self {
            Fallback::SwitchOff => 0,
            Fallback::NotEligible => 1,
            Fallback::HostUnavailable => 2,
            Fallback::Budget => 3,
            Fallback::Cap => 4,
            Fallback::AllocationFailed => 5,
            Fallback::ViewCopy => 6,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Fallback::SwitchOff => "switch off",
            Fallback::NotEligible => "not eligible",
            Fallback::HostUnavailable => "host unavailable",
            Fallback::Budget => "budget",
            Fallback::Cap => "cap",
            Fallback::AllocationFailed => "allocation failed",
            Fallback::ViewCopy => "view copy",
        }
    }
}

/// Copies alive whose GPU-visible side is system memory, as (count, bytes), by reason; and those
/// made since the start.
static FALLBACK_LIVE: [[AtomicU64; 2]; FALLBACKS] = [const { [const { AtomicU64::new(0) }; 2] }; FALLBACKS];
static FALLBACK_TOTAL: [[AtomicU64; 2]; FALLBACKS] = [const { [const { AtomicU64::new(0) }; 2] }; FALLBACKS];

/// A copy without a device-local side was made: count it while it lives.
pub(crate) fn fallback_add(bytes: u64, why: Fallback) {
    if bytes == 0 {
        return;
    }
    let i = why.index();
    FALLBACK_LIVE[i][0].fetch_add(1, Ordering::Relaxed);
    FALLBACK_LIVE[i][1].fetch_add(bytes, Ordering::Relaxed);
    FALLBACK_TOTAL[i][0].fetch_add(1, Ordering::Relaxed);
    FALLBACK_TOTAL[i][1].fetch_add(bytes, Ordering::Relaxed);
}

/// Bytes of copies alive now whose GPU-visible side is system memory.
pub(crate) fn fallback_live_bytes() -> u64 {
    let mut bytes = 0u64;
    for reason in [
        Fallback::SwitchOff,
        Fallback::NotEligible,
        Fallback::HostUnavailable,
        Fallback::Budget,
        Fallback::Cap,
        Fallback::AllocationFailed,
        Fallback::ViewCopy,
    ] {
        bytes += FALLBACK_LIVE[reason.index()][1].load(Ordering::Relaxed);
    }
    bytes
}

/// Such a copy went.
pub(crate) fn fallback_freed(bytes: u64, why: Fallback) {
    if bytes == 0 {
        return;
    }
    let i = why.index();
    FALLBACK_LIVE[i][0].fetch_sub(1, Ordering::Relaxed);
    FALLBACK_LIVE[i][1].fetch_sub(bytes, Ordering::Relaxed);
}

/// Directly backed copies: not copies at all, but buffers placed over the title's own memory
/// (`crate::inplace`, `crate::port`), so the GPU reads and writes the original backing bytes and
/// no mirror, refresh, send, compare or copy-back exists for them. Counted while they live and
/// since the start, windows and title buffers.
const DIRECT: usize = 2;
static DIRECT_LIVE: [[AtomicU64; 2]; DIRECT] = [const { [const { AtomicU64::new(0) }; 2] }; DIRECT];
static DIRECT_TOTAL: [[AtomicU64; 2]; DIRECT] = [const { [const { AtomicU64::new(0) }; 2] }; DIRECT];

fn direct_slot(window: bool) -> usize {
    usize::from(!window)
}

/// A copy was placed directly over title memory: count it while it lives.
pub(crate) fn direct_add(window: bool, bytes: u64) {
    let slot = &DIRECT_LIVE[direct_slot(window)];
    slot[0].fetch_add(1, Ordering::Relaxed);
    slot[1].fetch_add(bytes, Ordering::Relaxed);
    let slot = &DIRECT_TOTAL[direct_slot(window)];
    slot[0].fetch_add(1, Ordering::Relaxed);
    slot[1].fetch_add(bytes, Ordering::Relaxed);
}

/// A directly backed copy went.
pub(crate) fn direct_freed(window: bool, bytes: u64) {
    let slot = &DIRECT_LIVE[direct_slot(window)];
    slot[0].fetch_sub(1, Ordering::Relaxed);
    slot[1].fetch_sub(bytes, Ordering::Relaxed);
}

/// Bytes of copies alive now that the GPU reaches through the title's own backing.
pub(crate) fn direct_live_bytes() -> u64 {
    DIRECT_LIVE.iter().map(|slot| slot[1].load(Ordering::Relaxed)).sum()
}

/// Why a copy that asked for direct backing did not get it (the copy then went the old way).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum NoDirect {
    /// The title memory is not openable: not private memory committed whole, or view memory
    /// that is not one contiguous run of one section (scattered, holes, unmapped).
    NotOpenable,
    /// The in-place byte cap (`VICTORY_INPLACE_MB`) refused it.
    Cap,
    /// The device or driver refused the opening or the placed resource.
    HostRefused,
    /// No host device, or no `ID3D12Device13` for the part-opening call.
    HostUnavailable,
}

const NO_DIRECT: usize = 4;

impl NoDirect {
    fn index(self) -> usize {
        match self {
            NoDirect::NotOpenable => 0,
            NoDirect::Cap => 1,
            NoDirect::HostRefused => 2,
            NoDirect::HostUnavailable => 3,
        }
    }

}

/// Direct-backing asks refused since the start, as (count, bytes), by reason.
static NO_DIRECT_TOTAL: [[AtomicU64; 2]; NO_DIRECT] = [const { [const { AtomicU64::new(0) }; 2] }; NO_DIRECT];

/// A copy asked for direct backing and was refused: count it and its bytes with the reason.
pub(crate) fn direct_refused(bytes: u64, why: NoDirect) {
    let slot = &NO_DIRECT_TOTAL[why.index()];
    slot[0].fetch_add(1, Ordering::Relaxed);
    slot[1].fetch_add(bytes, Ordering::Relaxed);
}

/// The MB figures the placement line prints for fallback bytes. Split out so a unit slip (the line
/// once printed raw bytes as MB) has a test.
fn fallback_mib(bytes: u64) -> u64 {
    bytes >> 20
}

/// The placement line: what the API reported for the host buffers made since the start, the copies
/// still living in system memory because no device-local side was available and why, and the
/// system's DXGI groups to compare with. Logged every 5 seconds while `VICTORY_MEMORY_REPORT=1` is
/// set or a fallback copy is alive.
pub(crate) fn placement_line(memory: Option<[[u64; 4]; 2]>) {
    /// Most useful first.
    const ORDER: [Fallback; FALLBACKS] = [
        Fallback::Budget,
        Fallback::Cap,
        Fallback::AllocationFailed,
        Fallback::HostUnavailable,
        Fallback::NotEligible,
        Fallback::SwitchOff,
        Fallback::ViewCopy,
    ];
    // `VICTORY_MEMORY_REPORT=0` silences the line; =1 forces it when no copy is in system memory;
    // unset prints it only while such a copy is alive.
    let asked = std::env::var_os("VICTORY_MEMORY_REPORT");
    if asked.as_deref().is_some_and(|v| v == "0") {
        return;
    }
    let forced = asked.is_some();
    let live_bytes = fallback_live_bytes();
    // Also while copies are directly backed: the line is then the measurement of how much of the
    // copy machinery the direct path replaced (VICTORY_INPLACE / VICTORY_PORT_CONSTANTS runs).
    let live_direct = direct_live_bytes();
    if !forced && live_bytes == 0 && live_direct == 0 {
        return;
    }
    let (mut live_count, mut total_count, mut total_bytes) = (0u64, 0u64, 0u64);
    let mut reasons = String::new();
    for reason in ORDER {
        let i = reason.index();
        let n = FALLBACK_LIVE[i][0].load(Ordering::Relaxed);
        let b = FALLBACK_LIVE[i][1].load(Ordering::Relaxed);
        live_count += n;
        total_count += FALLBACK_TOTAL[i][0].load(Ordering::Relaxed);
        total_bytes += FALLBACK_TOTAL[i][1].load(Ordering::Relaxed);
        if n != 0 {
            reasons.push_str(&format!("{} {} MB, ", reason.name(), b >> 20));
        }
    }
    if reasons.ends_with(", ") {
        reasons.truncate(reasons.len() - 2);
    }
    let ((dw_n, dw_b), (db_n, db_b)) = (
        (DIRECT_LIVE[0][0].load(Ordering::Relaxed), DIRECT_LIVE[0][1].load(Ordering::Relaxed)),
        (DIRECT_LIVE[1][0].load(Ordering::Relaxed), DIRECT_LIVE[1][1].load(Ordering::Relaxed)),
    );
    let direct_total = (
        DIRECT_TOTAL[0][0].load(Ordering::Relaxed) + DIRECT_TOTAL[1][0].load(Ordering::Relaxed),
        DIRECT_TOTAL[0][1].load(Ordering::Relaxed) + DIRECT_TOTAL[1][1].load(Ordering::Relaxed),
    );
    let refused: Vec<String> = (0..NO_DIRECT)
        .filter_map(|i| {
            let n = NO_DIRECT_TOTAL[i][0].load(Ordering::Relaxed);
            (n != 0).then(|| format!("{} {n}", ["not openable", "cap", "host refused", "host unavailable"][i]))
        })
        .collect();
    let direct_detail = format!(
        "; directly backed copies (title memory in place, no host copy): alive {} windows {} MB, title buffers {} MB, {} MB in all; {} made since the start, {} MB{}",
        dw_n + db_n,
        dw_b >> 20,
        db_b >> 20,
        live_direct >> 20,
        direct_total.0,
        direct_total.1 >> 20,
        if refused.is_empty() { String::new() } else { format!("; no direct backing: {}", refused.join(", ")) }
    );
    let made = |class: HeapClass| {
        let [count, bytes] = &MADE_BY_CLASS[class.index()];
        (count.load(Ordering::Relaxed), bytes.load(Ordering::Relaxed) >> 20)
    };
    let (dl_n, dl_mb) = made(HeapClass::DeviceLocal);
    let (cv_n, cv_mb) = made(HeapClass::CpuVisible);
    let (up_n, up_mb) = made(HeapClass::Staging);
    let (rb_n, rb_mb) = made(HeapClass::Readback);
    let (mv_n, mv_mb) = made(HeapClass::MappedVram);
    let (ot_n, ot_mb) = made(HeapClass::Other);
    let (local_used, local_budget, shared_used, shared_budget) = match memory {
        Some([[budget, used, ..], [shared_budget, shared_used, ..]]) => {
            (used >> 20, budget >> 20, shared_used >> 20, shared_budget >> 20)
        }
        None => (0, 0, 0, 0),
    };
    let (live_mb, total_mb) = (fallback_mib(live_bytes), fallback_mib(total_bytes));
    let detail = if reasons.is_empty() { String::new() } else { format!(": {reasons}") };
    tracing::info!(
        "memory placement: host buffers the copy and transfer machinery made since the start, as the API reports them: \
         device-local {dl_n} ({dl_mb} MB), CPU-visible {cv_n} ({cv_mb} MB), staging {up_n} ({up_mb} MB), \
         readback {rb_n} ({rb_mb} MB), CPU-mapped VRAM {mv_n} ({mv_mb} MB), other {ot_n} ({ot_mb} MB); copies whose \
         GPU-visible side is system memory, alive {live_count} ({live_mb} MB){detail}, {total_count} ({total_mb} MB) \
         made since the start{direct_detail}; DXGI local {local_used}/{local_budget} MB, shared {shared_used}/{shared_budget} MB"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constrained_hosts_do_not_spend_unallocated_pagefile_growth() {
        assert_eq!(admission_commit(2 * GIB, 90 * GIB, true), 2 * GIB);
        assert_eq!(admission_commit(2 * GIB, 90 * GIB, false), 90 * GIB);
        assert_eq!(critical_floor(true, 4 * GIB), 4 * GIB);
        assert_eq!(critical_floor(false, 4 * GIB), 1536 * MIB);
        assert_eq!(critical_floor(true, 0), 1536 * MIB);
    }

    #[test]
    fn memory_is_short_below_a_tenth_of_the_pc_within_three_and_eight_gib() {
        use super::trim::{REST_LOW_YIELD_MS, REST_NORMAL_MS, handing_back, line, lines, rest, set_line};
        assert_eq!(line(64 * GIB, false, None), Some(64 * GIB / 10));
        assert_eq!(line(16 * GIB, false, None), Some(3 * GIB));
        assert_eq!(line(128 * GIB, false, None), Some(8 * GIB));
        assert_eq!(line(64 * GIB, false, Some(12_000)), Some(12_000 * MIB));
        assert_eq!(line(64 * GIB, true, Some(12_000)), None);
        // For its size: not unless asked; `auto` is half of RAM clamped to [8, 24] GiB; a number is MB.
        assert_eq!(set_line(64 * GIB, false, None), None);
        assert_eq!(set_line(64 * GIB, false, Some("0")), None);
        assert_eq!(set_line(64 * GIB, false, Some("auto")), Some(24 * GIB));
        assert_eq!(set_line(32 * GIB, false, Some("auto")), Some(16 * GIB));
        assert_eq!(set_line(8 * GIB, false, Some("auto")), Some(8 * GIB));
        assert_eq!(set_line(64 * GIB, false, Some(" 24000 ")), Some(24_000 * MIB));
        assert_eq!(set_line(64 * GIB, true, Some("auto")), None);
        // On unless turned off, whatever the PC has installed; and what that turns on.
        assert!(handing_back(None) && handing_back(Some("1")) && handing_back(Some("auto")) && handing_back(Some("")));
        assert!(!handing_back(Some("0")) && !handing_back(Some(" 0 ")));
        assert_eq!(lines(64 * GIB, false, false, None, None), (None, None));
        assert_eq!(lines(64 * GIB, true, false, None, None), (Some(64 * GIB / 10), Some(24 * GIB)));
        assert_eq!(lines(16 * GIB, true, false, None, None), (Some(3 * GIB), Some(8 * GIB)));
        // A line given outright holds with them off; nothing does with everything off.
        assert_eq!(lines(64 * GIB, false, false, Some(20_000), None), (Some(20_000 * MIB), None));
        assert_eq!(lines(64 * GIB, false, false, None, Some("auto")), (None, Some(24 * GIB)));
        assert_eq!(lines(16 * GIB, true, true, Some(20_000), Some("auto")), (None, None));
        // A trim that gave back less than 1 GiB rests 3 minutes; otherwise 90 seconds.
        assert_eq!(rest(100 * MIB), REST_LOW_YIELD_MS);
        assert_eq!(rest(509 * MIB), REST_LOW_YIELD_MS);
        assert_eq!(rest(4 * GIB), REST_NORMAL_MS);
    }

    #[test]
    fn trim_gate_requires_sustained_shortage_and_hysteresis_before_retriggering() {
        use super::trim::{HYSTERESIS_BYTES, REST_LOW_YIELD_MS, TrimGate, TrimReason};
        let short = Some(3240 * MIB);
        let size = Some(16 * GIB);
        let mut gate = TrimGate::new();

        // Transient 1-2 second dips just under 3240 MB do not trigger a trim.
        assert_eq!(gate.evaluate(1_000, 3183 * MIB, 10 * GIB, 0, 20_000, short, size, false), None);
        assert_eq!(gate.evaluate(2_000, 3205 * MIB, 10 * GIB, 0, 20_000, short, size, false), None);
        // Recovery above the line resets the streak.
        assert_eq!(gate.evaluate(3_000, 3300 * MIB, 10 * GIB, 0, 20_000, short, size, false), None);
        assert_eq!(gate.evaluate(4_000, 3183 * MIB, 10 * GIB, 0, 20_000, short, size, false), None);
        assert_eq!(gate.evaluate(5_000, 3183 * MIB, 10 * GIB, 0, 20_000, short, size, false), None);
        // Third consecutive sample below the line fires a non-emergency short trim.
        assert_eq!(
            gate.evaluate(6_000, 3183 * MIB, 10 * GIB, 0, 20_000, short, size, false),
            Some(TrimReason::Short { line: 3240 * MIB, emergency: false })
        );

        // While busy, concurrent polls are coalesced (never dispatch a second trim).
        assert_eq!(gate.evaluate(7_000, 3100 * MIB, 10 * GIB, 0, 20_000, short, size, true), None);

        // Trim completes having freed 509 MiB (< 1 GiB -> 180s cooldown + hysteresis armed).
        gate.record_complete(7_000, 509 * MIB, true);

        // 55s later, hovering at 3205 MB (within hysteresis) is blocked by cooldown and hysteresis.
        for t in [60_000, 61_000, 62_000] {
            assert_eq!(gate.evaluate(t, 3205 * MIB, 8 * GIB, 0, 20_000, short, size, false), None);
        }

        // Even after 180s cooldown elapses, hovering at 3205 MB without ever recovering above
        // `line + 512 MiB` (or dropping 512 MiB deeper) does NOT re-trigger thrashing.
        for t in [7_000 + REST_LOW_YIELD_MS, 8_000 + REST_LOW_YIELD_MS, 9_000 + REST_LOW_YIELD_MS] {
            assert_eq!(gate.evaluate(t, 3205 * MIB, 8 * GIB, 0, 20_000, short, size, false), None);
        }

        // Once free RAM genuinely recovers above `line + HYSTERESIS_BYTES`, the gate re-arms.
        let t_rec = 10_000 + REST_LOW_YIELD_MS;
        assert_eq!(
            gate.evaluate(t_rec, 3240 * MIB + HYSTERESIS_BYTES, 8 * GIB, 0, 20_000, short, size, false),
            None
        );
        // Three sustained samples below the line now trigger again.
        assert_eq!(gate.evaluate(t_rec + 1_000, 3100 * MIB, 8 * GIB, 0, 20_000, short, size, false), None);
        assert_eq!(gate.evaluate(t_rec + 2_000, 3100 * MIB, 8 * GIB, 0, 20_000, short, size, false), None);
        assert_eq!(
            gate.evaluate(t_rec + 3_000, 3100 * MIB, 8 * GIB, 0, 20_000, short, size, false),
            Some(TrimReason::Short { line: 3240 * MIB, emergency: false })
        );
    }

    #[test]
    fn trim_gate_emergency_bypasses_streak_and_uses_short_cooldown() {
        use super::trim::{REST_EMERGENCY_MS, TrimGate, TrimReason};
        let short = Some(3240 * MIB);
        let mut gate = TrimGate::new();

        // Below `line / 3` (< 1080 MiB): fires on the very first sample, even with quiet = 0.
        assert_eq!(
            gate.evaluate(1_000, 900 * MIB, 10 * GIB, 0, 0, short, None, false),
            Some(TrimReason::Short { line: 3240 * MIB, emergency: true })
        );
        gate.record_complete(2_000, GIB, true);

        // Blocked during the 15s emergency cooldown, allowed once it elapses.
        assert_eq!(gate.evaluate(2_000 + REST_EMERGENCY_MS - 1, 900 * MIB, 10 * GIB, 0, 0, short, None, false), None);
        assert_eq!(
            gate.evaluate(2_000 + REST_EMERGENCY_MS, 900 * MIB, 10 * GIB, 0, 0, short, None, false),
            Some(TrimReason::Short { line: 3240 * MIB, emergency: true })
        );
    }

    #[test]
    fn trim_targets_preserve_active_working_set_and_stop_on_recovery() {
        use super::trim::{
            EMERGENCY_FLOOR_BYTES, HYSTERESIS_BYTES, SOFT_FLOOR_BYTES, TrimReason, recovery_free_target,
            target_working_set, trim_goal_met,
        };
        // Size trim at 16 GiB line aims for 75% (12 GiB), never wiping down to 1.4 GiB.
        let size = TrimReason::Size { line: 16 * GIB };
        assert_eq!(target_working_set(17 * GIB, 0, size), 12 * GIB);
        assert_eq!(recovery_free_target(size), None);

        // Non-emergency short trim keeps at least half of current WS (and >= 4 GiB), and stops
        // as soon as free RAM recovers above `line + 512 MiB`.
        let short = TrimReason::Short { line: 3240 * MIB, emergency: false };
        assert_eq!(target_working_set(10 * GIB, 0, short), 5 * GIB);
        assert_eq!(target_working_set(6 * GIB, 0, short), SOFT_FLOOR_BYTES);
        assert_eq!(target_working_set(10 * GIB, 6 * GIB, short), 6 * GIB);
        let goal = recovery_free_target(short);
        assert_eq!(goal, Some(3240 * MIB + HYSTERESIS_BYTES));
        assert!(!trim_goal_met(8 * GIB, 3500 * MIB, 5 * GIB, goal));
        assert!(trim_goal_met(8 * GIB, 3240 * MIB + HYSTERESIS_BYTES, 5 * GIB, goal));
        assert!(trim_goal_met(5 * GIB, 3300 * MIB, 5 * GIB, goal));

        // Emergency short trim uses 2 GiB floor (or `min_ws` if higher).
        let emerg = TrimReason::Short { line: 3240 * MIB, emergency: true };
        assert_eq!(target_working_set(10 * GIB, 0, emerg), EMERGENCY_FLOOR_BYTES);
        assert_eq!(recovery_free_target(emerg), Some(3240 * MIB));
    }

    #[test]
    fn trim_gate_enforces_size_cooldown_min_ws_hysteresis_and_deep_shortage_override() {
        use super::trim::{HYSTERESIS_BYTES, REST_NORMAL_MS, REST_SIZE_MS, TrimGate, TrimReason};
        let short = Some(3240 * MIB);
        let size = Some(16 * GIB);
        let mut gate = TrimGate::new();

        // Working set at 13,028 MB on a 32 GB PC is below the 16 GiB auto size line: no trim.
        assert_eq!(gate.evaluate(10_000, 5855 * MIB, 13_028 * MIB, 0, 120_000, short, size, false), None);

        // Respects `min_ws + 1 GiB` floor hysteresis even when `size` is lower.
        assert_eq!(gate.evaluate(11_000, 8 * GIB, 16 * GIB, 16 * GIB, 120_000, short, size, false), None);
        assert_eq!(
            gate.evaluate(12_000, 8 * GIB, 17 * GIB, 16 * GIB, 120_000, short, size, false),
            Some(TrimReason::Size { line: 17 * GIB })
        );
        // Size trim completes with high yield (>= 1 GiB), yet size trims still wait 180s.
        gate.record_complete(13_000, 3 * GIB, false);
        assert_eq!(gate.evaluate(13_000 + REST_NORMAL_MS, 8 * GIB, 18 * GIB, 0, 120_000, short, size, false), None);
        assert_eq!(
            gate.evaluate(13_000 + REST_SIZE_MS, 8 * GIB, 18 * GIB, 0, 120_000, short, size, false),
            Some(TrimReason::Size { line: 16 * GIB })
        );

        // Deep shortage (> 512 MiB below line) overrides `need_recovery` once cooldown elapses.
        gate.record_complete(200_000, 2 * GIB, true);
        let t = 200_000 + REST_NORMAL_MS;
        let deep = 3240 * MIB - HYSTERESIS_BYTES - MIB;
        assert_eq!(gate.evaluate(t, deep, 10 * GIB, 0, 20_000, short, size, false), None);
        assert_eq!(gate.evaluate(t + 1_000, deep, 10 * GIB, 0, 20_000, short, size, false), None);
        assert_eq!(
            gate.evaluate(t + 2_000, deep, 10 * GIB, 0, 20_000, short, size, false),
            Some(TrimReason::Short { line: 3240 * MIB, emergency: false })
        );
    }

    #[test]
    fn the_drivers_shader_cache_files_are_told_by_their_name() {
        use super::cache_files::is_cache;
        assert!(is_cache(r"\Device\HarddiskVolume3\Users\x\AppData\Local\NVIDIA\DXCache\0002a9ddd953f4b6.nvph"));
        assert!(is_cache("33CBA9DDD953F4B6.NVPH"));
        assert!(!is_cache(r"\Device\HarddiskVolume3\cache\host-pipelines.bin"));
        assert!(!is_cache(r"\Device\HarddiskVolume3\a.nvph\shaders.rpf"));
        assert!(!is_cache(".nvph"));
        assert!(!is_cache(""));
    }

    #[test]
    fn heap_classes_come_from_the_heap_the_api_reports() {
        use windows::Win32::Graphics::Direct3D12::*;
        let of = |props: D3D12_HEAP_PROPERTIES| class_of_properties(&props);
        assert_eq!(
            of(D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            }),
            HeapClass::DeviceLocal
        );
        assert_eq!(
            of(D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_UPLOAD,
                ..Default::default()
            }),
            HeapClass::Staging
        );
        assert_eq!(
            of(D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_READBACK,
                ..Default::default()
            }),
            HeapClass::Readback
        );
        assert_eq!(
            of(D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_GPU_UPLOAD,
                ..Default::default()
            }),
            HeapClass::MappedVram
        );
        assert_eq!(
            of(D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            }),
            HeapClass::CpuVisible
        );
        // A custom heap that is not the CPU-visible write-back one is not classified
        // as system memory the shaders reach.
        assert_eq!(
            of(D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            }),
            HeapClass::Other
        );
    }

    #[test]
    fn fallback_bytes_are_printed_in_mib() {
        assert_eq!(fallback_mib(0), 0);
        assert_eq!(fallback_mib((1 << 20) - 1), 0);
        assert_eq!(fallback_mib(1 << 20), 1);
        assert_eq!(fallback_mib(4 << 20), 4);
        assert_eq!(fallback_mib(3 << 30), 3 * 1024);
    }

    #[test]
    fn a_fallback_copy_is_counted_while_it_lives_and_after() {
        let live = || FALLBACK_LIVE[Fallback::Cap.index()][1].load(Ordering::Relaxed);
        let made = || FALLBACK_TOTAL[Fallback::Cap.index()][1].load(Ordering::Relaxed);
        let (live_before, made_before) = (live(), made());
        fallback_add(1 << 20, Fallback::Cap);
        assert_eq!(live(), live_before + (1 << 20));
        assert_eq!(made(), made_before + (1 << 20));
        fallback_freed(1 << 20, Fallback::Cap);
        assert_eq!(live(), live_before);
        assert_eq!(made(), made_before + (1 << 20), "what was made stays counted");
    }

    #[test]
    fn pagefile_entries_say_their_volume_and_largest_size() {
        let f = parse_pagefile(r"?:\pagefile.sys", "C:").unwrap();
        assert_eq!((f.root.as_str(), f.max_mb), (r"C:\", None));
        let f = parse_pagefile(r"d:\pagefile.sys 0 0", "C:").unwrap();
        assert_eq!((f.root.as_str(), f.max_mb), (r"D:\", None));
        let f = parse_pagefile(r"C:\pagefile.sys 16384 49152", "C:").unwrap();
        assert_eq!((f.root.as_str(), f.max_mb), (r"C:\", Some(49152)));
        assert!(parse_pagefile("", "C:").is_none());
    }

    #[test]
    fn bake_and_lookahead_leave_room_for_live_game_allocations() {
        for (commit, bake, lookahead, growth) in [
            (128 * MIB, false, false, false),
            (256 * MIB, true, false, false),
            (512 * MIB, true, true, false),
            (768 * MIB, true, true, false),
            (1024 * MIB, true, true, true),
        ] {
            assert_eq!(has_upload_reserve(commit, true), bake);
            assert_eq!(has_upload_reserve(commit, false), lookahead);
            assert_eq!(has_growth_reserve(commit, false), growth);
        }
    }

    #[test]
    fn a_budget_of_a_16_gb_pc_is_small_and_one_of_32_is_not() {
        assert!(small_budget(7224 * MIB));
        assert!(!small_budget(16 * GIB));
        assert!(!small_budget(0), "no answer is not a small budget");
    }

    #[test]
    fn either_constraint_enters_pressure_and_both_must_recover() {
        assert!(next_pressure(false, 12 * GIB, 4 * GIB));
        assert!(next_pressure(false, 3 * GIB, 16 * GIB));
        assert!(next_pressure(true, 4 * GIB, 7 * GIB));
        assert!(next_pressure(true, 6 * GIB, 5 * GIB));
        assert!(!next_pressure(true, 5 * GIB, 6 * GIB));
        assert!(!next_pressure(false, 4 * GIB, 5 * GIB));
    }

    #[test]
    fn prefetch_respects_existing_budgets_and_resumes_after_recovery() {
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB - 1), 512 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, false, 2 * GIB), 512 << 20);
        assert_eq!(prefetch_limit(0, true, true, false, 0), 0);
        assert_eq!(prefetch_limit(8 << 20, true, true, false, 0), 8 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, false, false, 0), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, true, false, 0), 16 << 20);
        assert_eq!(prefetch_limit(192 << 20, false, false, false, 0), 192 << 20);
    }

    #[test]
    fn host_texture_idle_follows_host_commit_not_only_the_card() {
        assert_eq!(host_texture_idle_for(20 * GIB, 64 * GIB), None);
        assert_eq!(host_texture_idle_for(16 * GIB, 64 * GIB), None);
        assert_eq!(host_texture_idle_for(15 * GIB, 64 * GIB), Some(5_000));
        assert_eq!(host_texture_idle_for(8 * GIB, 64 * GIB), Some(5_000));
        assert_eq!(host_texture_idle_for(7 * GIB, 64 * GIB), Some(1_000));
        assert_eq!(host_texture_idle_for(9 * GIB, 32 * GIB), None);
        assert_eq!(host_texture_idle_for(7 * GIB, 32 * GIB), Some(1_000));
        assert_eq!(host_texture_idle_for(GIB, 0), None);
    }

    #[test]
    fn a_scaled_default_takes_the_switch_and_falls_back_by_host_size() {
        // An explicit value decides on any host, 0 included.
        assert_eq!(scaled_default_with(true, Some(0), 128, 1024), 0);
        assert_eq!(scaled_default_with(false, Some(7), 128, 1024), 7);
        // Unset: the small host's value under 24 GiB of RAM, the large one's on
        // bigger machines.
        assert_eq!(scaled_default_with(true, None, 128, 1024), 128);
        assert_eq!(scaled_default_with(false, None, 128, 1024), 1024);
    }

    #[test]
    fn a_working_set_minimum_is_what_is_asked_and_at_most_half_the_memory() {
        assert_eq!(working_set_minimum(0, 16 * GIB), None, "nothing asked");
        assert_eq!(working_set_minimum(6144, 16 * GIB), Some((6 * GIB, false)));
        assert_eq!(working_set_minimum(8192, 16 * GIB), Some((8 * GIB, false)), "exactly half is not cut");
        assert_eq!(working_set_minimum(12288, 16 * GIB), Some((8 * GIB, true)), "cut to half");
        assert_eq!(working_set_minimum(u64::MAX, 16 * GIB), Some((8 * GIB, true)), "a huge value does not wrap");
        assert_eq!(working_set_minimum(1 << 44, 16 * GIB), Some((8 * GIB, true)), "2^64 bytes do not wrap to 0");
        assert_eq!(working_set_minimum(6144, 1), None, "half of the memory is nothing");
    }
}
