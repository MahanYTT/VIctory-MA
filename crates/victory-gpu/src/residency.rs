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
fn commit_growth(status: &MEMORYSTATUSEX) -> u64 {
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
/// --keep-memory`) turns it off. For a day (30 November 2026) it was on by itself only where
/// less than 48 GiB was installed. That was taken back: the session that stood still for
/// 16.8 s (below) was on a PC of 64 GB with other programs open, so what counts is the memory
/// free at the time, which the lines below go by, not the memory installed. Stand-ins for PCs
/// with 32 and 16 GB needed it to get through the world's load at all (free memory at 263 and
/// 144 MB). What it can do to the display driver, and what is done about that, is in
/// [`quiet`] below. A line given outright (`VICTORY_TRIM_MB`, `VICTORY_TRIM_SET_MB`) is an
/// ask of its own, also with it off; `VICTORY_TRIM=0` turns everything off.
///
/// When the PC runs short: below `VICTORY_TRIM_MB` MB free, or unless that is given below a
/// tenth of the PC's memory, 3 GiB at least and 8 GiB at most.
///
/// Most of what the process holds in memory it does not touch. Measured on 2026-11-29 (RTX 3090
/// Ti, 64 GB, the prologue at 2560x1440 with frame generation): a working set of 40.0 GB with
/// 5.0 GB of the PC's memory left; emptied once from outside, 2.3 GB, and 3.8 GB half a minute
/// later with the game running on, the PC's available memory at 24.5 GB and no frame of the
/// seconds after over 62 ms (as before it). What lay there: 13.1 GB of the display driver's own
/// shader cache files, mapped by it and read at the start; the title's heaps and pages as it
/// left them; our own heaps; windows of title memory nothing reads again.
///
/// Windows takes such pages itself when memory runs out, but late, and then from every program
/// at once: on that PC a play session with more held by other programs ran down to 2.6 GB free
/// and stood still for 16.8 s. So the layer does it for its own process first, on a thread of
/// its own: what is taken stays valid (a page touched again comes back without the disk while
/// it is still in memory), pages locked for the card are not taken, and nothing the title or
/// the layer reads changes.
///
/// It is done again no sooner than half a minute later, and two minutes later when the last
/// one gave back less than 512 MB (the memory is then held by others, or in use).
///
/// **For its size too** (`VICTORY_TRIM_SET_MB`; `auto` unless turned off): whenever the
/// process holds more than that in memory, whatever the PC has free, and then no sooner than
/// two minutes after the last time. `auto` is two fifths of the PC's memory, 6 GiB at least
/// and 20 at most. With the whole working set emptied every 30 s
/// for a run the process stayed between 2 and 17 GB and the frames came as without (6.4 ms
/// from one to the next and 58 over 50 ms, against 7.2 and 47). What Windows does with what it
/// is handed: pages of files are free at once; pages the process had written stay in memory
/// until something else wants the room, and only then go to the page file. With memory to
/// spare the page file's use did not move through runs with this on (2,031 to 2,051 MB before,
/// during and after); on a stand-in for a 16 GB PC it rose by 2.1 GB, pages of other programs.
/// What the game committed is given back when it ends.
///
/// **Not while the display driver makes pipelines** ([`quiet`]). Three runs of thirty in which
/// the working set was emptied in the first minute and a half stood still about 101 s in,
/// where the game's world begins and its pipelines are first drawn, and the title ended itself
/// as it does after a frame of half a minute (two of some 340 runs without did the same). The
/// stacks of one (`run.rs`, the stall watch) have a thread of Direct3D's inside NVIDIA's
/// `NvMemMapStoragex.dll`, the driver's store of compiled programs in mapped files, holding the
/// driver's lock, and thirteen of our pipeline threads and one that translates a list waiting
/// for it. The pages of those files had been taken out of the process shortly before. So for
/// its size the working set is emptied only when no pipeline has been made or loaded for a
/// minute and none waits to be; when the PC is short of memory, after ten seconds of that, or
/// at once below a third of the line.
mod trim {
    use super::{GIB, MIB};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    static BUSY: AtomicBool = AtomicBool::new(false);
    /// When the last one ended (coarse ms; 0: none yet), and what it gave back, bytes.
    static LAST: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

    /// The line in bytes under which memory is short on a PC of `total` bytes; `None`: off.
    pub(super) fn line(total: u64, off: bool, mb: Option<u64>) -> Option<u64> {
        if off {
            return None;
        }
        Some(mb.map_or((total / 10).clamp(3 * GIB, 8 * GIB), |mb| mb * MIB))
    }

    /// The size in bytes over which the process's memory is handed back whatever the PC has
    /// free, on a PC of `total` bytes: a number of MB, or `auto` (two fifths of the PC's
    /// memory, 6 GiB at least and 20 at most). `None`: not for its size.
    pub(super) fn set_line(total: u64, off: bool, spec: Option<&str>) -> Option<u64> {
        match spec.map(str::trim) {
            _ if off => None,
            None | Some("") | Some("0") => None,
            Some("auto") => Some((total / 5 * 2).clamp(6 * GIB, 20 * GIB)),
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

    /// How long after a trim that gave back `gave` bytes the next may come, ms.
    pub(super) fn rest(gave: u64) -> u64 {
        if gave < 512 * MIB { 120_000 } else { 30_000 }
    }

    fn working_set() -> u64 {
        use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
        // SAFETY: our own process and a sized structure.
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
        c.WorkingSetSize as u64
    }

    /// Asked once a second with the PC's free and whole memory.
    pub(super) fn look(physical: u64, total: u64) {
        let min_ws = super::WORKING_SET_MIN.load(Ordering::Relaxed);
        let ws = working_set();
        if min_ws > 0 && ws <= min_ws {
            return;
        }
        let (line, set) = asked(total);
        let quiet = super::quiet();
        let short = line.filter(|line| physical < *line && (quiet >= 10_000 || physical < *line / 3));
        // (The process's size is asked for only where the PC is not short already;
        // 1 GiB hysteresis above `min_ws` stops repeated trims right at the floor.)
        let large = if short.is_none() && quiet >= 60_000 {
            let floor = if min_ws > 0 { min_ws.saturating_add(1024 * super::MIB) } else { 0 };
            set.map(|s| s.max(floor)).filter(|line| ws >= *line)
        } else {
            None
        };
        if short.is_none() && large.is_none() {
            return;
        }
        let now = crate::host::coarse_ms();
        let last = LAST[0].load(Ordering::Relaxed);
        let wait = rest(LAST[1].load(Ordering::Relaxed)).max(if short.is_some() { 0 } else { 120_000 });
        if last != 0 && now.saturating_sub(last) < wait {
            return;
        }
        if BUSY.swap(true, Ordering::Relaxed) {
            return;
        }
        let spawned = std::thread::Builder::new().name("victory-trim".into()).spawn(move || {
            use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
            use windows_sys::Win32::System::Threading::GetCurrentProcess;
            let (set, began) = (working_set(), std::time::Instant::now());
            // SAFETY: our own process; the call takes pages out of its working set and changes
            // nothing they hold.
            let ok = unsafe { K32EmptyWorkingSet(GetCurrentProcess()) } != 0;
            let took = began.elapsed().as_millis();
            let free = super::physical_free();
            let (private, shared) = super::where_memory_is();
            let gave = free.saturating_sub(physical);
            let why = match (short, large) {
                (Some(line), _) => {
                    format!("the PC ran short of memory ({} MB free, under the line of {} MB)", physical / MIB, line / MIB)
                }
                (None, Some(line)) => {
                    format!("the process held {} MB, over the line of {} MB (play --keep-memory: left with it)", set / MIB, line / MIB)
                }
                (None, None) => String::new(),
            };
            tracing::warn!(
                target: "victory_gpu::memory",
                "{why}: the process's memory it does not touch was handed back in {took} ms (VICTORY_TRIM=0: not done): \
                 {} -> {} MB in the working set, {} MB free now{}; {} MB private, {} MB of the PC's memory shared with the card in use",
                set / MIB,
                working_set() / MIB,
                free / MIB,
                if ok { "" } else { "; Windows refused" },
                private / MIB,
                shared / MIB
            );
            LAST[1].store(gave, Ordering::Relaxed);
            LAST[0].store(crate::host::coarse_ms().max(1), Ordering::Relaxed);
            BUSY.store(false, Ordering::Relaxed);
        });
        if spawned.is_err() {
            BUSY.store(false, Ordering::Relaxed);
        }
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
        use super::trim::{line, rest};
        assert_eq!(line(64 * GIB, false, None), Some(64 * GIB / 10));
        assert_eq!(line(16 * GIB, false, None), Some(3 * GIB));
        assert_eq!(line(128 * GIB, false, None), Some(8 * GIB));
        assert_eq!(line(64 * GIB, false, Some(12_000)), Some(12_000 * MIB));
        assert_eq!(line(64 * GIB, true, Some(12_000)), None);
        // For its size: not unless asked; `auto` by the PC's memory; a number is MB.
        use super::trim::set_line;
        assert_eq!(set_line(64 * GIB, false, None), None);
        assert_eq!(set_line(64 * GIB, false, Some("0")), None);
        assert_eq!(set_line(64 * GIB, false, Some("auto")), Some(20 * GIB));
        assert_eq!(set_line(32 * GIB, false, Some("auto")), Some(32 * GIB / 5 * 2));
        assert_eq!(set_line(8 * GIB, false, Some("auto")), Some(6 * GIB));
        assert_eq!(set_line(64 * GIB, false, Some(" 24000 ")), Some(24_000 * MIB));
        assert_eq!(set_line(64 * GIB, true, Some("auto")), None);
        // On unless turned off, whatever the PC has installed; and what that turns on.
        use super::trim::{handing_back, lines};
        assert!(handing_back(None) && handing_back(Some("1")) && handing_back(Some("auto")) && handing_back(Some("")));
        assert!(!handing_back(Some("0")) && !handing_back(Some(" 0 ")));
        assert_eq!(lines(64 * GIB, false, false, None, None), (None, None));
        assert_eq!(lines(64 * GIB, true, false, None, None), (Some(64 * GIB / 10), Some(20 * GIB)));
        assert_eq!(lines(16 * GIB, true, false, None, None), (Some(3 * GIB), Some(16 * GIB / 5 * 2)));
        // A line given outright holds with them off; nothing does with everything off.
        assert_eq!(lines(64 * GIB, false, false, Some(20_000), None), (Some(20_000 * MIB), None));
        assert_eq!(lines(64 * GIB, false, false, None, Some("auto")), (None, Some(20 * GIB)));
        assert_eq!(lines(16 * GIB, true, true, Some(20_000), Some("auto")), (None, None));
        // A trim that gave back little is not repeated for two minutes.
        assert_eq!(rest(100 * MIB), 120_000);
        assert_eq!(rest(4 * GIB), 30_000);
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
