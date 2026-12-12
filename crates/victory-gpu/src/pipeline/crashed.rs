//! Fingerprint-versioned `warm-bad.txt` quarantine and in-process VEH guard for
//! host shader compiler crashes (`amdxc64.dll`) during pipeline creation.
//!
//! - `warm-bad.txt` entries carry `<key> fp=<16-hex-fingerprint> <reason>` so
//!   updates to the translator, crate build, shader replacements, GPU vendor,
//!   or driver version retry previously quarantined pipelines automatically,
//!   while manual bare-key lines remain quarantined regardless of fingerprint
//!   (`VICTORY_WARM_BAD=0` / `VICTORY_WARM_BAD=0` leaves the list unread).
//! - While a pipeline worker compiles inside the AMD D3D12 driver
//!   (`Compile::begin`), a first-handler vectored exception handler catches
//!   unmapped or near-null access violations (`EXCEPTION_ACCESS_VIOLATION`
//!   with fault address `< 0x10000` or `MEM_FREE`) inside `amdxc64.dll` on
//!   that worker, signals `victory-pipeline-watch` with zero allocations/locks
//!   in the handler, and parks the faulted worker thread safely so the watcher
//!   can quarantine the key immediately, wake waiting draws, release queue
//!   counters, and spawn a replacement worker (`VICTORY_COMPILER_GUARD=0`
//!   disables the VEH guard).

#![cfg(windows)]

use std::cell::Cell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::Shader;

pub(crate) const WARM_BAD_FILE: &str = "warm-bad.txt";

const MAX_SLOTS: usize = 256;
const MAX_REPLACEMENTS: u64 = 128;
const STUCK_AFTER_CRASH: Duration = Duration::from_secs(120);

static COMPILER_MODULE: AtomicUsize = AtomicUsize::new(0);
static COMPLETED_COMPILES: AtomicU64 = AtomicU64::new(0);
static SKIPPED_BAD: AtomicU64 = AtomicU64::new(0);
static GUARD_CAUGHT: AtomicU64 = AtomicU64::new(0);
static BAD_KEYS: Mutex<Option<HashSet<String>>> = Mutex::new(None);

static CRASHED: [AtomicBool; MAX_SLOTS] = [const { AtomicBool::new(false) }; MAX_SLOTS];
static FAULT_ADDR: [AtomicU64; MAX_SLOTS] = [const { AtomicU64::new(0) }; MAX_SLOTS];
static FAULT_RIP: [AtomicU64; MAX_SLOTS] = [const { AtomicU64::new(0) }; MAX_SLOTS];
static FAULT_WRITE: [AtomicBool; MAX_SLOTS] = [const { AtomicBool::new(false) }; MAX_SLOTS];
static NEXT_SLOT: AtomicUsize = AtomicUsize::new(0);
static CRASH_EVENT: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_JOBS: Mutex<Vec<Option<ActiveJob>>> = Mutex::new(Vec::new());

thread_local! {
    static WORKER_SLOT: Cell<usize> = const { Cell::new(usize::MAX) };
    static COMPILING: Cell<bool> = const { Cell::new(false) };
}

pub(super) struct ActiveJob {
    pub key: String,
    pub shaders: String,
    pub recover: Box<dyn FnOnce() + Send>,
}

fn warm_bad_disabled() -> bool {
    victory_core::switch::env("VICTORY_WARM_BAD")
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

pub(super) fn guard_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        victory_core::switch::env("VICTORY_COMPILER_GUARD")
            .is_none_or(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
    })
}

pub(super) fn amd_host() -> bool {
    static AMD: OnceLock<bool> = OnceLock::new();
    *AMD.get_or_init(|| crate::host::host().is_some_and(crate::host::Host::is_amd))
}

/// True when the in-process AMD compiler VEH guard is active.
pub(super) fn guard_active() -> bool {
    CRASH_EVENT.load(Ordering::Acquire) != 0
}

fn driver_version() -> i64 {
    static VERSION: OnceLock<i64> = OnceLock::new();
    *VERSION.get_or_init(|| {
        use windows::Win32::Graphics::Dxgi::*;
        use windows::core::Interface;
        let Some(host) = crate::host::host() else {
            return 0;
        };
        // SAFETY: plain DXGI factory / adapter query for a live D3D12 device.
        unsafe {
            CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
                .and_then(|factory| factory.EnumAdapterByLuid::<IDXGIAdapter1>(host.device.GetAdapterLuid()))
                .and_then(|adapter| adapter.CheckInterfaceSupport(&IDXGIDevice::IID))
                .unwrap_or(0)
        }
    })
}

fn warm_fingerprint() -> String {
    let mut h = blake3::Hasher::new();
    for source in victory_shader::sources() {
        h.update(source.as_bytes());
    }
    h.update(env!("CARGO_PKG_VERSION").as_bytes());
    h.update(&crate::shader_replace::identity());
    h.update(&[u8::from(amd_host())]);
    h.update(&driver_version().to_le_bytes());
    h.finalize().to_hex()[..16].to_owned()
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn format_bad_entry(key: &str, fingerprint: &str, reason: &str) -> String {
    if reason.is_empty() {
        format!("{key} fp={fingerprint}")
    } else {
        format!("{key} fp={fingerprint} {reason}")
    }
}

fn parse_bad_keys(text: &str, fingerprint: &str) -> HashSet<String> {
    let mut keys = HashSet::new();
    for line in text.lines() {
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };
        if let Some(second) = parts.next() {
            if let Some(fp) = second.strip_prefix("fp=")
                && is_hex(fp, 16)
            {
                if fp == fingerprint {
                    keys.insert(first.to_owned());
                }
                continue;
            }
            if is_hex(first, 16) && is_hex(second, 32) {
                if first == fingerprint {
                    keys.insert(second.to_owned());
                }
                continue;
            }
        }
        keys.insert(first.to_owned());
    }
    keys
}

fn bad_keys<R>(f: impl FnOnce(&mut HashSet<String>) -> R) -> R {
    let mut keys = BAD_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    let keys = keys.get_or_insert_with(|| {
        if warm_bad_disabled() {
            return HashSet::new();
        }
        let listed = super::blobs::dir()
            .and_then(|d| std::fs::read_to_string(d.join(WARM_BAD_FILE)).ok())
            .unwrap_or_default();
        if listed.is_empty() {
            return HashSet::new();
        }
        let fp = warm_fingerprint();
        let parsed = parse_bad_keys(&listed, &fp);
        if !parsed.is_empty() {
            tracing::warn!(
                pipelines = parsed.len(),
                file = WARM_BAD_FILE,
                fingerprint = %fp,
                "quarantined pipelines from warm-bad.txt will be skipped (VICTORY_WARM_BAD=0 to retry)"
            );
        }
        parsed
    });
    f(keys)
}

pub(super) fn is_bad_key(key: &str) -> bool {
    !warm_bad_disabled() && bad_keys(|keys| keys.contains(key))
}

pub(super) fn left_out(key: &str, shaders: &[Arc<Shader>]) -> Option<&'static str> {
    if !is_bad_key(key) {
        return None;
    }
    SKIPPED_BAD.fetch_add(1, Ordering::Relaxed);
    tracing::warn!(
        key,
        shaders = ?shaders,
        "pipeline: left out, driver compiler crashed making it before (warm-bad.txt; VICTORY_WARM_BAD=0 to retry)"
    );
    Some("the host's compiler crashed making it before (warm-bad.txt), left out")
}

pub(super) fn skipped_bad() -> u64 {
    SKIPPED_BAD.load(Ordering::Relaxed)
}

pub(super) fn caught_workers() -> u64 {
    GUARD_CAUGHT.load(Ordering::Relaxed)
}

pub(super) fn next_slot() -> usize {
    NEXT_SLOT.fetch_add(1, Ordering::Relaxed)
}

pub(super) fn set_worker_slot(slot: usize) {
    WORKER_SLOT.set(slot);
}

pub(super) struct Compile {
    slot: usize,
}

impl Compile {
    pub(super) fn begin(
        slot: usize,
        key: String,
        shaders: String,
        recover: Box<dyn FnOnce() + Send>,
    ) -> Compile {
        if slot < MAX_SLOTS
            && CRASH_EVENT.load(Ordering::Acquire) != 0
            && compiler_module() != 0
        {
            let mut jobs = ACTIVE_JOBS.lock().unwrap_or_else(|e| e.into_inner());
            if jobs.len() < MAX_SLOTS {
                jobs.resize_with(MAX_SLOTS, || None);
            }
            jobs[slot] = Some(ActiveJob {
                key,
                shaders,
                recover,
            });
            COMPILING.set(true);
        }
        Compile { slot }
    }
}

impl Drop for Compile {
    fn drop(&mut self) {
        if COMPILING.replace(false) && self.slot < MAX_SLOTS {
            COMPLETED_COMPILES.fetch_add(1, Ordering::Relaxed);
            let mut jobs = ACTIVE_JOBS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(job) = jobs.get_mut(self.slot) {
                *job = None;
            }
        }
    }
}

pub(super) fn guard_start(waiting_count: fn() -> u64) {
    use windows_sys::Win32::System::Diagnostics::Debug::AddVectoredExceptionHandler;
    use windows_sys::Win32::System::Threading::CreateEventW;
    static ONCE: std::sync::Once = std::sync::Once::new();
    if !guard_on() || !amd_host() || crate::host::on_wine() {
        return;
    }
    ONCE.call_once(|| {
        // SAFETY: unnamed auto-reset Win32 event with default security attributes.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if event.is_null() {
            tracing::warn!("no event for driver compiler crash guard: compiler crashes are not caught");
            return;
        }
        let event_addr = event as usize;
        let spawned = std::thread::Builder::new()
            .name("victory-pipeline-watch".into())
            .spawn(move || watch(event_addr, waiting_count));
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "no watcher thread for driver compiler crash guard");
            return;
        }
        CRASH_EVENT.store(event_addr, Ordering::Release);
        // SAFETY: `compiler_crashed` lives for the process lifetime; `1` puts it ahead of Breakpad.
        unsafe {
            AddVectoredExceptionHandler(1, Some(compiler_crashed));
        }
        tracing::info!(
            max_replacements = MAX_REPLACEMENTS,
            "AMD driver compiler crash guard active on pipeline workers (VICTORY_COMPILER_GUARD=0 to disable)"
        );
    });
}

/// Resolve the AMD compiler before entering driver code. The VEH compares
/// memory allocation bases so it never needs the loader lock.
fn compiler_module() -> usize {
    let cached = COMPILER_MODULE.load(Ordering::Acquire);
    if cached != 0 {
        return cached;
    }
    // SAFETY: name is a NUL-terminated wide literal; the D3D12 device holds the driver loaded.
    let handle = unsafe {
        windows::Win32::System::LibraryLoader::GetModuleHandleW(windows::core::w!("amdxc64.dll"))
    };
    let base = handle.map_or(0, |h| h.0 as usize);
    if base != 0 {
        COMPILER_MODULE.store(base, Ordering::Release);
    }
    base
}

unsafe extern "system" fn compiler_crashed(
    info: *mut windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS,
) -> i32 {
    use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, NTSTATUS};
    use windows_sys::Win32::System::Memory::{MEM_FREE, MEMORY_BASIC_INFORMATION, VirtualQuery};
    use windows_sys::Win32::System::Threading::{SetEvent, Sleep};
    const CONTINUE_SEARCH: i32 = 0;
    if info.is_null() {
        return CONTINUE_SEARCH;
    }
    // SAFETY: OS passes valid `EXCEPTION_POINTERS` during SEH dispatch.
    unsafe {
        if (*info).ExceptionRecord.is_null() || (*info).ContextRecord.is_null() {
            return CONTINUE_SEARCH;
        }
        let record = &*(*info).ExceptionRecord;
        if record.ExceptionCode != EXCEPTION_ACCESS_VIOLATION as NTSTATUS
            || record.NumberParameters < 2
        {
            return CONTINUE_SEARCH;
        }
        if !COMPILING.try_with(|c| c.get()).unwrap_or(false) {
            return CONTINUE_SEARCH;
        }
        let slot = WORKER_SLOT.try_with(|s| s.get()).unwrap_or(usize::MAX);
        if slot >= MAX_SLOTS {
            return CONTINUE_SEARCH;
        }
        let module = COMPILER_MODULE.load(Ordering::Acquire);
        let mut region = MEMORY_BASIC_INFORMATION::default();
        if module == 0
            || VirtualQuery(record.ExceptionAddress, &mut region, std::mem::size_of_val(&region)) == 0
            || region.AllocationBase as usize != module
        {
            return CONTINUE_SEARCH;
        }
        let fault_addr = record.ExceptionInformation[1];
        if fault_addr >= 0x10000 {
            let mut fault_region = MEMORY_BASIC_INFORMATION::default();
            if VirtualQuery(
                fault_addr as *const _,
                &mut fault_region,
                std::mem::size_of_val(&fault_region),
            ) == 0
                || fault_region.State != MEM_FREE
            {
                return CONTINUE_SEARCH;
            }
        }
        let _ = COMPILING.try_with(|c| c.set(false));
        FAULT_ADDR[slot].store(fault_addr as u64, Ordering::Relaxed);
        FAULT_WRITE[slot].store(record.ExceptionInformation[0] == 1, Ordering::Relaxed);
        #[cfg(target_arch = "x86_64")]
        FAULT_RIP[slot].store((*(*info).ContextRecord).Rip, Ordering::Relaxed);
        CRASHED[slot].store(true, Ordering::Release);
        let event = CRASH_EVENT.load(Ordering::Acquire);
        if event != 0 {
            SetEvent(event as windows_sys::Win32::Foundation::HANDLE);
        }
        loop {
            Sleep(u32::MAX - 1);
        }
    }
}

fn watch(event: usize, waiting_count: fn() -> u64) {
    use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};
    let created = || COMPLETED_COMPILES.load(Ordering::Relaxed);
    let mut since: Option<(Instant, u64)> = None;
    loop {
        let wait_ms = if since.is_some() { 5_000 } else { INFINITE };
        // SAFETY: `event` handle remains valid for the process lifetime.
        unsafe { WaitForSingleObject(event as windows_sys::Win32::Foundation::HANDLE, wait_ms) };
        for (slot, crashed) in CRASHED.iter().enumerate() {
            if crashed.swap(false, Ordering::AcqRel) {
                lost(slot);
                since = Some((Instant::now(), created()));
            }
        }
        if let Some((at, then)) = since {
            let waiting = waiting_count();
            if created() != then {
                since = None;
            } else if waiting == 0 {
                since = Some((Instant::now(), then));
            } else if at.elapsed() >= STUCK_AFTER_CRASH {
                crate::host::fail(format_args!(
                    "pipelines: none created in {} s since AMD driver compiler crashed, with {} waiting: \
                     driver stuck inside crashed compile; quarantined pipeline recorded in warm-bad.txt \
                     (relaunch to continue from cache; VICTORY_COMPILER_GUARD=0 to disable guard)",
                    STUCK_AFTER_CRASH.as_secs(),
                    waiting
                ));
            }
        }
    }
}

/// Appends `line` to the list at `path` as a line of its own, in one write.
fn append_line(path: &std::path::Path, line: &str) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut file = std::fs::OpenOptions::new().create(true).read(true).append(true).open(path)?;
    let mut last = [b'\n'];
    if file.metadata()?.len() > 0 {
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
    }
    let before = if last == [b'\n'] { "" } else { "\n" };
    file.write_all(format!("{before}{line}\n").as_bytes())
}

fn lost(slot: usize) {
    let job = {
        let mut jobs = ACTIVE_JOBS.lock().unwrap_or_else(|e| e.into_inner());
        jobs.get_mut(slot).and_then(Option::take)
    };
    let Some(job) = job else {
        return;
    };
    let fault_count = GUARD_CAUGHT.fetch_add(1, Ordering::Relaxed) + 1;
    let rip = FAULT_RIP[slot].load(Ordering::Relaxed);
    let addr = FAULT_ADDR[slot].load(Ordering::Relaxed);
    let op = if FAULT_WRITE[slot].load(Ordering::Relaxed) { "write" } else { "read" };
    let module_base = COMPILER_MODULE.load(Ordering::Acquire) as u64;
    let offset = rip.saturating_sub(module_base);
    tracing::error!(
        key = %job.key,
        shaders = %job.shaders,
        rip = format_args!("amdxc64.dll+{offset:#x}"),
        access = op,
        address = format_args!("{addr:#x}"),
        caught = fault_count,
        "AMD driver compiler crashed making a pipeline; quarantining in warm-bad.txt and continuing (VICTORY_COMPILER_GUARD=0 to disable)"
    );
    if !warm_bad_disabled() {
        let newly_inserted = bad_keys(|keys| keys.insert(job.key.clone()));
        if newly_inserted && let Some(dir) = super::blobs::dir() {
            let path = dir.join(WARM_BAD_FILE);
            let fp = warm_fingerprint();
            let reason = format!("amdxc64.dll+{offset:#x} ({op} {addr:#x}): {}", job.shaders);
            let line = format_bad_entry(&job.key, &fp, &reason);
            if let Err(error) = append_line(&path, &line) {
                tracing::warn!(%error, "could not record AMD compiler crash in warm-bad.txt");
            }
        }
    }
    if fault_count > MAX_REPLACEMENTS {
        crate::host::fail(format_args!(
            "AMD shader compiler exceeded {MAX_REPLACEMENTS} worker replacements in one run (relaunch to continue with warm-bad.txt quarantine)"
        ));
    }
    (job.recover)();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warm_bad_list_expires_with_fingerprint_and_skips_comments() {
        let k_stale = "a".repeat(32);
        let k_warm = "b".repeat(32);
        let k_no_reason = "c".repeat(32);
        let k_tab = "d".repeat(32);
        let k_fp_first = "e".repeat(32);
        let k_legacy = "f".repeat(32);
        let k_bare = "1".repeat(32);
        let k_bad_tag = "2".repeat(32);

        let warm_line = format_bad_entry(&k_warm, "8899aabbccddeeff", "amdxc64.dll+0x1234");
        assert_eq!(warm_line.split(' ').next(), Some(k_warm.as_str()));
        let stale_line = format_bad_entry(&k_stale, "0011223344556677", "exit code: 0xc0000005");
        let no_reason_line = format_bad_entry(&k_no_reason, "8899aabbccddeeff", "");
        assert_eq!(no_reason_line, format!("{k_no_reason} fp=8899aabbccddeeff"));

        let text = format!(
            "\n   \n# comment\n   # indented comment\n\
             {stale_line}\n\
             {warm_line}\n\
             {no_reason_line}\n\
             \t{k_tab}\tfp=8899aabbccddeeff\tended the compiler\n\
             8899aabbccddeeff {k_fp_first} legacy fp-first\n\
             {k_legacy} legacy crash\n\
             {k_bare}\n\
             manual-skip-key reason\n\
             {k_bad_tag} fp=nothex reason\n"
        );

        assert_eq!(
            parse_bad_keys(&text, "8899aabbccddeeff"),
            HashSet::from([
                k_warm,
                k_no_reason,
                k_tab,
                k_fp_first,
                k_legacy.clone(),
                k_bare.clone(),
                "manual-skip-key".to_owned(),
                k_bad_tag.clone(),
            ])
        );
        assert_eq!(
            parse_bad_keys(&text, "0011223344556677"),
            HashSet::from([
                k_stale,
                k_legacy.clone(),
                k_bare.clone(),
                "manual-skip-key".to_owned(),
                k_bad_tag.clone(),
            ])
        );
        assert_eq!(
            parse_bad_keys(&text, "ffffffffffffffff"),
            HashSet::from([k_legacy, k_bare, "manual-skip-key".to_owned(), k_bad_tag])
        );
    }

    #[test]
    fn warm_fingerprint_is_stable_and_versioned() {
        let a = warm_fingerprint();
        let b = warm_fingerprint();
        assert_eq!(a.len(), 16);
        assert!(is_hex(&a, 16));
        assert_eq!(a, b);
    }
}
