//! Built-in Multi-Frame Generation (MFG) unlocker (`2x`–`6x`,
//! `gamingwithhomie/larp` ee741fe, 7b14e1d, 0890fd3, GPL-3.0-or-later) plus
//! external proxy detection.
//!
//! - On RTX 50 (`Blackwell`), hardware natively supports up to `6x` (`5`
//!   generated frames) without patching any NVIDIA binary.
//! - On RTX 40 (`Ada`), when `VICTORY_MFG_UNLOCKER=1` (or `VICTORY_FORCE_RTX40_3X=1`)
//!   is enabled and no external `MFGUnlocker` proxy DLL owns the session, scans
//!   loaded `nvngx_dlssg*.dll` and NVIDIA OTA `\models\dlssg\*.bin` modules in
//!   memory for the 13-byte `ngx_mfg_gate` check, verifies uniqueness, bounded
//!   forward `disp32` (`0x10..=0x400`), branch target `cmp r8d, 1`, valid SEH
//!   unwind entries in the image, and `PAGE_EXECUTE_READ` protection, and patches
//!   `[0x0f, 0x84]` to `[0xeb, 0x04]` via `PAGE_EXECUTE_WRITECOPY`.
//! - On RTX 20 / RTX 30 (`AmpereTuring`), detects external `MFGUnlocker` /
//!   `mfg\winmm.dll` modules via `loaded()` / `observe()`.

use std::fmt::Display;
use std::path::Path;
use std::sync::atomic::{
    AtomicBool, AtomicU8, AtomicU32,
    Ordering::{self, Acquire, Release},
};
use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleExW, GetProcAddress};

use super::{Library, wide};

static ACTIVE: AtomicBool = AtomicBool::new(false);

const MODULES: &[&str] = &[
    "MFGUnlocker.dll", "dxgi.dll", "winmm.dll", "version.dll", "d3d12.dll", "dinput8.dll",
    "winhttp.dll", "xinput1_4.dll", "RTXMFGCore.dll", "RTX40MFGCore.dll", "RTX30MFGCore.dll",
    "RTX30FGCore.dll", "RTX30FG3xCore.dll",
];

#[repr(C)]
#[derive(Default)]
struct Status {
    size: u32,
    version: u32,
    backend_owner: u32,
    duplicate_suppressed: u32,
    _overlay_status: [u64; 6],
}

const _: () = assert!(size_of::<Status>() == 64);

impl Status {
    fn active(&self) -> bool {
        self.version == 1 && self.backend_owner != 0 && self.duplicate_suppressed == 0
    }
}

/// Whether an in-process or external MFG Unlocker backend is active in the current process.
pub fn loaded() -> bool {
    gate_patched()
        || ACTIVE.load(Acquire)
        || MODULES.iter().any(|name| {
            let wide_name = wide(Path::new(name));
            let mut module = std::ptr::null_mut();
            // SAFETY: terminated module name and out pointer; never loads from disk.
            if unsafe { GetModuleHandleExW(0, wide_name.as_ptr(), &mut module) } == 0
                || module.is_null()
            {
                return false;
            }
            let library = Library(module);
            observe(library.0, name)
        })
}

/// Checks an external unlocker's exports while the caller keeps `module` loaded.
pub(super) fn observe(module: HMODULE, dll: impl Display) -> bool {
    if module.is_null() {
        return false;
    }
    // SAFETY: caller keeps `module` loaded and export names are NUL-terminated.
    let active = unsafe {
        if let Some(query) = GetProcAddress(module, c"MfgUnlockSingleModuleQuery".as_ptr().cast()) {
            let query: unsafe extern "system" fn(*mut Status) -> i32 = std::mem::transmute(query);
            let mut status = Status { size: size_of::<Status>() as u32, ..Status::default() };
            let active = query(&mut status) != 0 && status.active();
            if !active {
                tracing::warn!(
                    %dll,
                    backend_owner = status.backend_owner,
                    duplicate_suppressed = status.duplicate_suppressed,
                    "MFG Unlocker DLL is loaded but its backend is inactive"
                );
            }
            active
        } else {
            GetProcAddress(module, c"MfgUnlockCoreLoaded".as_ptr().cast()).is_some()
        }
    };
    if active && !ACTIVE.swap(true, Release) {
        tracing::info!(%dll, "MFG Unlocker external backend detected before Streamline initialization");
    }
    active
}

/// NVIDIA GPU architecture class used for built-in MFG unlocker policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arch {
    Blackwell,
    Ada,
    AmpereTuring,
    Other,
}

impl Arch {
    const fn to_u8(self) -> u8 {
        match self {
            Arch::Blackwell => 0,
            Arch::Ada => 1,
            Arch::AmpereTuring => 2,
            Arch::Other => 3,
        }
    }

    const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Arch::Blackwell),
            1 => Some(Arch::Ada),
            2 => Some(Arch::AmpereTuring),
            3 => Some(Arch::Other),
            _ => None,
        }
    }
}

const ARCH_UNSET: u8 = u8::MAX;
const IMAGE_DOS_SIGNATURE: u16 = 0x5A4D;
const IMAGE_NT_SIGNATURE: u32 = 0x0000_4550;
const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
const IMAGE_NT_OPTIONAL_HDR64_MAGIC: u16 = 0x020B;
const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;

/// 13-byte `ngx_mfg_gate` signature in `nvngx_dlssg.dll` (310.1+):
/// `test dl, dl; jz +disp32; mov esi, <3|5>`.
const GATE_SIG_HEAD: [u8; 2] = [0x84, 0xd2];
const GATE_ORIG_JCC: [u8; 2] = [0x0f, 0x84];
const GATE_PATCHED_JMP: [u8; 2] = [0xeb, 0x04];
const GATE_TARGET_CMP_R8D_1: [u8; 4] = [0x41, 0x83, 0xf8, 0x01];
const GATE_DISP32_MIN: i32 = 0x10;
const GATE_DISP32_MAX: i32 = 0x400;

static ARCH: AtomicU8 = AtomicU8::new(ARCH_UNSET);
static GATE_PATCHED: AtomicBool = AtomicBool::new(false);
static GATE_MISSING: AtomicBool = AtomicBool::new(false);
static GATE_REJECTED: AtomicBool = AtomicBool::new(false);
static GATE_MAX_GENERATED: AtomicU32 = AtomicU32::new(5);

pub(crate) fn parse_enabled(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on"))
}

/// Whether built-in MFG unlocking is enabled (`VICTORY_MFG_UNLOCKER=1` or `VICTORY_FORCE_RTX40_3X=1`).
pub fn enabled() -> bool {
    parse_enabled(std::env::var("VICTORY_MFG_UNLOCKER").ok().as_deref())
        || parse_enabled(std::env::var("VICTORY_FORCE_RTX40_3X").ok().as_deref())
}

pub fn gate_patched() -> bool {
    GATE_PATCHED.load(Acquire)
}

pub(crate) fn classify_adapter_description(description: &str) -> Arch {
    let upper = description.to_ascii_uppercase();
    let has_ada = upper
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| w == "ADA");
    if has_ada || upper.contains("L40") || (upper.contains("RTX 40") && !upper.contains("QUADRO")) {
        Arch::Ada
    } else if (upper.contains("RTX 50") && !upper.contains("QUADRO")) || upper.contains("BLACKWELL") {
        Arch::Blackwell
    } else if upper.contains("RTX 30")
        || upper.contains("RTX 20")
        || upper.contains("RTX A")
        || upper.contains("QUADRO RTX")
        || upper.contains("TITAN RTX")
    {
        Arch::AmpereTuring
    } else {
        Arch::Other
    }
}

fn arch_from_desc(
    desc: &windows::Win32::Graphics::Dxgi::DXGI_ADAPTER_DESC1,
    skip_flags: u32,
) -> Option<Arch> {
    if (desc.Flags & skip_flags) != 0 || desc.VendorId != 0x10DE {
        return None;
    }
    let len = desc
        .Description
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(desc.Description.len());
    let name = String::from_utf16_lossy(&desc.Description[..len]);
    Some(classify_adapter_description(&name))
}

fn detect_arch_dxgi() -> Arch {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, CreateDXGIFactory2, DXGI_ADAPTER_FLAG_REMOTE,
        DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_CREATE_FACTORY_FLAGS,
        DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, IDXGIAdapter1, IDXGIFactory1, IDXGIFactory6,
    };
    let skip_flags = (DXGI_ADAPTER_FLAG_SOFTWARE.0 | DXGI_ADAPTER_FLAG_REMOTE.0) as u32;
    let mut fallback: Option<Arch> = None;

    // SAFETY: standard DXGI high-performance adapter enumeration.
    if let Ok(factory6) = unsafe { CreateDXGIFactory2::<IDXGIFactory6>(DXGI_CREATE_FACTORY_FLAGS(0)) } {
        for index in 0..32 {
            // SAFETY: sequential enumeration on a live factory.
            let Ok(adapter) = (unsafe {
                factory6.EnumAdapterByGpuPreference::<IDXGIAdapter1>(
                    index,
                    DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
                )
            }) else {
                break;
            };
            // SAFETY: querying adapter descriptor on a live adapter.
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            if let Some(detected) = arch_from_desc(&desc, skip_flags) {
                if detected != Arch::Other {
                    return detected;
                }
                fallback.get_or_insert(detected);
            }
        }
        if let Some(arch) = fallback {
            return arch;
        }
    }

    // SAFETY: fallback DXGI adapter enumeration.
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return Arch::Other;
    };
    for index in 0..32 {
        // SAFETY: sequential enumeration on a live factory.
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        // SAFETY: querying adapter descriptor on a live adapter.
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if let Some(detected) = arch_from_desc(&desc, skip_flags) {
            if detected != Arch::Other {
                return detected;
            }
            fallback.get_or_insert(detected);
        }
    }
    fallback.unwrap_or(Arch::Other)
}

/// Records the selected D3D12 device adapter's architecture via LUID.
pub fn set_device_adapter(luid: windows::Win32::Foundation::LUID) {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1,
        IDXGIFactory1, IDXGIFactory4,
    };
    // SAFETY: looking up the DXGI adapter matching `luid`.
    let adapter = unsafe {
        CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|factory| factory.EnumAdapterByLuid::<IDXGIAdapter1>(luid))
            .ok()
    }
    .or_else(|| {
        // SAFETY: fallback adapter enumeration comparing LUID.
        let factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }.ok()?;
        for index in 0..32 {
            // SAFETY: sequential enumeration on a live factory.
            let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
                break;
            };
            // SAFETY: querying adapter descriptor on a live adapter.
            if let Ok(desc) = unsafe { adapter.GetDesc1() }
                && desc.AdapterLuid.LowPart == luid.LowPart
                && desc.AdapterLuid.HighPart == luid.HighPart
            {
                return Some(adapter);
            }
        }
        None
    });

    let Some(adapter) = adapter else { return };
    // SAFETY: querying adapter descriptor on a live adapter.
    let Ok(desc) = (unsafe { adapter.GetDesc1() }) else { return };
    let detected = if desc.VendorId == 0x10DE {
        let len = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..len]);
        classify_adapter_description(&name)
    } else {
        Arch::Other
    };
    ARCH.store(detected.to_u8(), Release);
}

pub fn arch() -> Arch {
    if let Some(cached) = Arch::from_u8(ARCH.load(Acquire)) {
        return cached;
    }
    let detected = detect_arch_dxgi();
    let _ = ARCH.compare_exchange(ARCH_UNSET, detected.to_u8(), Ordering::AcqRel, Acquire);
    Arch::from_u8(ARCH.load(Acquire)).unwrap_or(detected)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ExecSection {
    rva: u32,
    size: u32,
}

#[derive(Debug, PartialEq, Eq)]
struct PeLayout {
    size_of_image: u32,
    exec_sections: Vec<ExecSection>,
}

fn read_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
    let slice = bytes.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    let slice = bytes.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_i32_le(bytes: &[u8], off: usize) -> Option<i32> {
    let slice = bytes.get(off..off.checked_add(4)?)?;
    Some(i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn parse_pe_layout(headers: &[u8]) -> Option<PeLayout> {
    if read_u16_le(headers, 0)? != IMAGE_DOS_SIGNATURE {
        return None;
    }
    let e_lfanew = read_i32_le(headers, 0x3C)?;
    if !(0x40..=0x10_000).contains(&e_lfanew) {
        return None;
    }
    let nt = e_lfanew as usize;
    if read_u32_le(headers, nt)? != IMAGE_NT_SIGNATURE {
        return None;
    }
    let file_header = nt.checked_add(4)?;
    if read_u16_le(headers, file_header)? != IMAGE_FILE_MACHINE_AMD64 {
        return None;
    }
    let num_sections = usize::from(read_u16_le(headers, file_header + 2)?);
    let opt_size = usize::from(read_u16_le(headers, file_header + 16)?);
    if opt_size < 112 {
        return None;
    }
    let opt_header = file_header.checked_add(20)?;
    if read_u16_le(headers, opt_header)? != IMAGE_NT_OPTIONAL_HDR64_MAGIC {
        return None;
    }
    let size_of_image = read_u32_le(headers, opt_header + 56)?;
    let sec_table = opt_header.checked_add(opt_size)?;
    let table_bytes = num_sections.checked_mul(40)?;
    let _ = headers.get(sec_table..sec_table.checked_add(table_bytes)?)?;

    let mut exec_sections = Vec::new();
    for idx in 0..num_sections {
        let sec = sec_table + idx * 40;
        let virtual_size = read_u32_le(headers, sec + 8)?;
        let virtual_address = read_u32_le(headers, sec + 12)?;
        let raw_size = read_u32_le(headers, sec + 16)?;
        let characteristics = read_u32_le(headers, sec + 36)?;
        if (characteristics & IMAGE_SCN_MEM_EXECUTE) == 0 {
            continue;
        }
        let span = if virtual_size != 0 { virtual_size } else { raw_size };
        if virtual_address < size_of_image && span > 0 {
            exec_sections.push(ExecSection {
                rva: virtual_address,
                size: span.min(size_of_image - virtual_address),
            });
        }
    }
    Some(PeLayout { size_of_image, exec_sections })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GateKind {
    Unpatched,
    AlreadyPatched,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GateCandidate {
    rva: u32,
    patch_rva: u32,
    disp32: i32,
    target_rva: u32,
    kind: GateKind,
    max_gen: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GateScanResult {
    Found(GateCandidate),
    NotFound,
    Ambiguous(usize),
    Invalid(&'static str),
}

struct ExecSlice<'a> {
    rva: u32,
    bytes: &'a [u8],
}

fn match_gate_window(win: &[u8]) -> Option<(GateKind, i32, u32)> {
    if win.len() < 13 || win[0..2] != GATE_SIG_HEAD {
        return None;
    }
    let kind = if win[2..4] == GATE_ORIG_JCC {
        GateKind::Unpatched
    } else if win[2..4] == GATE_PATCHED_JMP {
        GateKind::AlreadyPatched
    } else {
        return None;
    };
    let disp32 = i32::from_le_bytes([win[4], win[5], win[6], win[7]]);
    if !(GATE_DISP32_MIN..=GATE_DISP32_MAX).contains(&disp32) {
        return None;
    }
    if win[8] != 0xbe || !matches!(win[9], 3 | 5) || win[10..13] != [0x00, 0x00, 0x00] {
        return None;
    }
    Some((kind, disp32, u32::from(win[9])))
}

fn scan_and_validate_gate(
    sections: &[ExecSlice<'_>],
    size_of_image: u32,
    read_target_4: impl Fn(u32) -> Option<[u8; 4]>,
    verify_seh: impl Fn(u32, u32) -> bool,
) -> GateScanResult {
    let mut matches: Vec<(u32, GateKind, i32, u32)> = Vec::new();
    for sec in sections {
        for (offset, win) in sec.bytes.windows(13).enumerate() {
            if let Some((kind, disp32, max_gen)) = match_gate_window(win) {
                let Some(rva) = u32::try_from(offset).ok().and_then(|o| sec.rva.checked_add(o)) else {
                    continue;
                };
                matches.push((rva, kind, disp32, max_gen));
            }
        }
    }
    if matches.is_empty() {
        return GateScanResult::NotFound;
    }
    if matches.len() != 1 {
        return GateScanResult::Ambiguous(matches.len());
    }
    let (rva, kind, disp32, max_gen) = matches[0];
    let Some(patch_rva) = rva.checked_add(2) else {
        return GateScanResult::Invalid("patch RVA overflow");
    };
    let target = i64::from(rva) + 8 + i64::from(disp32);
    if target < 0 || target + 4 > i64::from(size_of_image) {
        return GateScanResult::Invalid("gate branch target is outside module bounds");
    }
    let target_rva = target as u32;
    if read_target_4(target_rva) != Some(GATE_TARGET_CMP_R8D_1) {
        return GateScanResult::Invalid("gate branch target does not start with cmp r8d, 1");
    }
    let Some(seh_end_rva) = target_rva.checked_add(3) else {
        return GateScanResult::Invalid("SEH target RVA overflow");
    };
    if !verify_seh(rva, seh_end_rva) {
        return GateScanResult::Invalid("gate site and branch target do not share valid SEH entries in this image");
    }
    GateScanResult::Found(GateCandidate {
        rva,
        patch_rva,
        disp32,
        target_rva,
        kind,
        max_gen,
    })
}

fn is_readable_protect(protect: u32) -> bool {
    use windows_sys::Win32::System::Memory::{
        PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_GUARD,
        PAGE_NOCACHE, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOMBINE, PAGE_WRITECOPY,
    };
    if (protect & (PAGE_GUARD | PAGE_NOCACHE | PAGE_WRITECOMBINE)) != 0 {
        return false;
    }
    matches!(
        protect & 0xFF,
        PAGE_READONLY
            | PAGE_READWRITE
            | PAGE_WRITECOPY
            | PAGE_EXECUTE_READ
            | PAGE_EXECUTE_READWRITE
            | PAGE_EXECUTE_WRITECOPY
    )
}

fn range_is_readable(start: *const u8, len: usize) -> bool {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
    if len == 0 {
        return true;
    }
    let mut cursor = start as usize;
    let Some(end) = cursor.checked_add(len) else {
        return false;
    };
    while cursor < end {
        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: `mbi` is valid stack storage for `VirtualQuery`.
        let queried = unsafe { VirtualQuery(cursor as *const _, &mut mbi, size_of_val(&mbi)) };
        if queried == 0 || mbi.State != MEM_COMMIT || !is_readable_protect(mbi.Protect) {
            return false;
        }
        let region_end = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
        if region_end <= cursor {
            return false;
        }
        cursor = region_end;
    }
    true
}

#[derive(Debug, PartialEq, Eq)]
enum PatchOutcome {
    Patched { rva: u32, max_gen: u32 },
    AlreadyPatched { max_gen: u32 },
    GateMissing,
    Rejected(&'static str),
}

fn inspect_and_patch_module(module: HMODULE) -> PatchOutcome {
    use std::sync::atomic::AtomicU16;
    use windows_sys::Win32::System::Diagnostics::Debug::{FlushInstructionCache, RtlLookupFunctionEntry};
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
        PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, VirtualProtect, VirtualQuery,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let base = module as *const u8;
    if base.is_null() {
        return PatchOutcome::Rejected("null module handle");
    }
    let mut hdr_mbi = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: `hdr_mbi` is valid stack storage for `VirtualQuery`.
    if unsafe { VirtualQuery(base.cast(), &mut hdr_mbi, size_of_val(&hdr_mbi)) } == 0
        || hdr_mbi.State != MEM_COMMIT
        || !is_readable_protect(hdr_mbi.Protect)
    {
        return PatchOutcome::Rejected("module header is not readable");
    }
    let hdr_avail = (hdr_mbi.BaseAddress as usize)
        .saturating_add(hdr_mbi.RegionSize)
        .saturating_sub(base as usize)
        .min(0x10_000);
    if hdr_avail < 0x100 {
        return PatchOutcome::Rejected("module header region too small");
    }
    // SAFETY: `VirtualQuery` confirmed `hdr_avail` committed readable bytes starting at `base`.
    let header_bytes = unsafe { std::slice::from_raw_parts(base, hdr_avail) };
    let Some(layout) = parse_pe_layout(header_bytes) else {
        return PatchOutcome::Rejected("invalid PE64 header");
    };

    let mut sections = Vec::with_capacity(layout.exec_sections.len());
    for sec in &layout.exec_sections {
        // SAFETY: `sec.rva` is bounded by `size_of_image`, and `range_is_readable` checks pages first.
        let sec_ptr = unsafe { base.add(sec.rva as usize) };
        if !range_is_readable(sec_ptr, sec.size as usize) {
            continue;
        }
        // SAFETY: `range_is_readable` confirmed every page in `[sec_ptr .. sec_ptr + sec.size]` is readable.
        let bytes = unsafe { std::slice::from_raw_parts(sec_ptr, sec.size as usize) };
        sections.push(ExecSlice { rva: sec.rva, bytes });
    }

    let scan = scan_and_validate_gate(
        &sections,
        layout.size_of_image,
        |target_rva| {
            let end = target_rva.checked_add(4)?;
            if end > layout.size_of_image {
                return None;
            }
            // SAFETY: `target_rva + 4 <= size_of_image`, guarded by `range_is_readable`.
            let ptr = unsafe { base.add(target_rva as usize) };
            if !range_is_readable(ptr, 4) {
                return None;
            }
            // SAFETY: 4 readable bytes verified by `range_is_readable`.
            Some(unsafe { ptr.cast::<[u8; 4]>().read_unaligned() })
        },
        |rva, seh_end_rva| {
            let base_u64 = base as u64;
            let mut img_a = 0u64;
            let mut img_b = 0u64;
            // SAFETY: querying SEH unwind metadata for addresses within the loaded module.
            let fn_a = unsafe { RtlLookupFunctionEntry(base_u64 + u64::from(rva), &mut img_a, std::ptr::null_mut()) };
            // SAFETY: querying SEH unwind metadata for addresses within the loaded module.
            let fn_b = unsafe { RtlLookupFunctionEntry(base_u64 + u64::from(seh_end_rva), &mut img_b, std::ptr::null_mut()) };
            !fn_a.is_null() && !fn_b.is_null() && img_a == base_u64 && img_b == base_u64
        },
    );

    let cand = match scan {
        GateScanResult::Found(cand) => cand,
        GateScanResult::NotFound => return PatchOutcome::GateMissing,
        GateScanResult::Ambiguous(_) => return PatchOutcome::Rejected("multiple gate signature matches"),
        GateScanResult::Invalid(why) => return PatchOutcome::Rejected(why),
    };

    // SAFETY: `cand.patch_rva` lies inside a validated executable section of `module`.
    let patch_ptr = unsafe { base.add(cand.patch_rva as usize) };
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: `mbi` is valid stack storage for `VirtualQuery`.
    if unsafe { VirtualQuery(patch_ptr.cast(), &mut mbi, size_of_val(&mbi)) } == 0 || mbi.State != MEM_COMMIT {
        return PatchOutcome::Rejected("patch page is not committed");
    }
    let remaining = (mbi.BaseAddress as usize)
        .saturating_add(mbi.RegionSize)
        .saturating_sub(patch_ptr as usize);
    if remaining < 2 {
        return PatchOutcome::Rejected("patch crosses memory region");
    }

    if cand.kind == GateKind::AlreadyPatched {
        let base_prot = mbi.Protect & 0xFF;
        if (mbi.Protect & PAGE_GUARD) == 0
            && matches!(base_prot, PAGE_EXECUTE_READ | PAGE_EXECUTE_WRITECOPY | PAGE_EXECUTE_READWRITE)
        {
            return PatchOutcome::AlreadyPatched { max_gen: cand.max_gen };
        }
        return PatchOutcome::Rejected("unexpected page protection on already-patched gate");
    }

    if (mbi.Protect & 0xFF) != PAGE_EXECUTE_READ || (mbi.Protect & PAGE_GUARD) != 0 {
        return PatchOutcome::Rejected("gate page is not PAGE_EXECUTE_READ");
    }

    let mut old_protect = 0u32;
    // SAFETY: `patch_ptr` is within a committed `PAGE_EXECUTE_READ` region of at least 2 bytes.
    if unsafe { VirtualProtect(patch_ptr.cast(), 2, PAGE_EXECUTE_WRITECOPY, &mut old_protect) } == 0 {
        return PatchOutcome::Rejected("VirtualProtect(PAGE_EXECUTE_WRITECOPY) failed");
    }

    // SAFETY: `patch_ptr` is committed and writable for 2 bytes under `PAGE_EXECUTE_WRITECOPY`.
    unsafe {
        if (patch_ptr as usize).is_multiple_of(2) {
            (*(patch_ptr as *const AtomicU16)).store(u16::from_le_bytes(GATE_PATCHED_JMP), Ordering::SeqCst);
        } else {
            std::ptr::write_unaligned(
                patch_ptr.cast::<u16>().cast_mut(),
                u16::from_le_bytes(GATE_PATCHED_JMP),
            );
        }
        FlushInstructionCache(GetCurrentProcess(), patch_ptr.cast(), 2);
    }

    let mut restored = 0u32;
    // SAFETY: restores `old_protect` on the patched 2-byte range.
    unsafe {
        VirtualProtect(patch_ptr.cast(), 2, old_protect, &mut restored);
    }

    PatchOutcome::Patched {
        rva: cand.rva,
        max_gen: cand.max_gen,
    }
}

pub(crate) fn is_dlssg_provider_path(full_path: &str, file_name: &str) -> bool {
    let file_name_lower = file_name.to_ascii_lowercase();
    if file_name_lower.contains("nvngx_dlssg") {
        return true;
    }
    let full_path_lower = full_path.to_ascii_lowercase();
    (full_path_lower.contains("\\models\\dlssg\\") || full_path_lower.contains("/models/dlssg/"))
        && file_name_lower.ends_with(".bin")
}

/// Scans loaded `nvngx_dlssg*.dll` and NVIDIA OTA `\models\dlssg\*.bin` modules
/// and patches the Ada `ngx_mfg_gate` check when `enabled() && arch() == Arch::Ada`.
pub fn try_unlock_loaded_providers() {
    use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;
    use windows_sys::Win32::System::ProcessStatus::EnumProcessModules;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    if !enabled() || loaded() || arch() != Arch::Ada {
        return;
    }

    // SAFETY: pseudo-handle requiring no close.
    let process = unsafe { GetCurrentProcess() };
    let mut modules: Vec<HMODULE> = vec![std::ptr::null_mut(); 512];
    let mut needed = 0u32;
    loop {
        let cap_bytes = (modules.len() * size_of::<HMODULE>()) as u32;
        // SAFETY: `modules` is writable for `cap_bytes` bytes.
        if unsafe { EnumProcessModules(process, modules.as_mut_ptr(), cap_bytes, &mut needed) } == 0 {
            return;
        }
        let count = (needed as usize) / size_of::<HMODULE>();
        if count <= modules.len() {
            modules.truncate(count);
            break;
        }
        modules.resize(count, std::ptr::null_mut());
    }

    let mut path_buf = [0u16; 1024];
    let mut any_patched = false;
    let mut any_missing = false;
    let mut any_rejected = false;
    let mut discovered_max_gen: Option<u32> = None;

    for module in modules {
        if module.is_null() {
            continue;
        }
        // SAFETY: `module` was returned by `EnumProcessModules`; `path_buf` is valid UTF-16 storage.
        let len = unsafe { GetModuleFileNameW(module, path_buf.as_mut_ptr(), path_buf.len() as u32) };
        if len == 0 {
            continue;
        }
        let full_path = String::from_utf16_lossy(&path_buf[..len as usize]);
        let file_name = full_path
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(full_path.as_str());
        if !is_dlssg_provider_path(&full_path, file_name) {
            continue;
        }

        match inspect_and_patch_module(module) {
            PatchOutcome::Patched { rva, max_gen } => {
                any_patched = true;
                discovered_max_gen = Some(max_gen);
                tracing::info!(
                    module = %file_name,
                    rva = format_args!("{rva:#x}"),
                    max_x = max_gen + 1,
                    "MFG Unlocker: Ada ngx_mfg_gate patched in-process"
                );
            }
            PatchOutcome::AlreadyPatched { max_gen } => {
                any_patched = true;
                discovered_max_gen = Some(max_gen);
                tracing::debug!(
                    module = %file_name,
                    max_x = max_gen + 1,
                    "MFG Unlocker: Ada ngx_mfg_gate already patched"
                );
            }
            PatchOutcome::GateMissing => {
                any_missing = true;
                tracing::warn!(
                    module = %file_name,
                    "MFG Unlocker: nvngx_dlssg lacks multi-frame gate; holding Ada at 2x"
                );
            }
            PatchOutcome::Rejected(why) => {
                any_rejected = true;
                tracing::warn!(
                    module = %file_name,
                    reason = why,
                    "MFG Unlocker: Ada ngx_mfg_gate validation rejected patch; holding safe cap"
                );
            }
        }
    }

    if any_patched {
        if let Some(max_gen) = discovered_max_gen {
            GATE_MAX_GENERATED.store(max_gen.clamp(1, 5), Release);
        }
        GATE_PATCHED.store(true, Release);
        GATE_MISSING.store(false, Release);
        GATE_REJECTED.store(false, Release);
    } else if !GATE_PATCHED.load(Acquire) {
        if any_missing {
            GATE_MISSING.store(true, Release);
        }
        if any_rejected {
            GATE_REJECTED.store(true, Release);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn effective_max_generated_with(
    native_most: u32,
    arch: Arch,
    enabled: bool,
    external: bool,
    gate_patched: bool,
    gate_missing: bool,
    gate_rejected: bool,
    gate_max: u32,
) -> u32 {
    if !enabled && !external {
        return native_most.clamp(1, 5);
    }
    match arch {
        Arch::Ada => {
            if external {
                5
            } else if gate_patched {
                gate_max.clamp(1, 5)
            } else if gate_missing || gate_rejected {
                1
            } else {
                native_most.clamp(1, 5)
            }
        }
        Arch::Blackwell => native_most.clamp(1, 5),
        Arch::AmpereTuring | Arch::Other => {
            if external {
                5
            } else {
                native_most.clamp(1, 5)
            }
        }
    }
}

/// Effective maximum generated frames per title frame (`1` = 2x, `5` = 6x).
pub fn effective_max_generated(native_most: u32) -> u32 {
    effective_max_generated_with(
        native_most,
        arch(),
        enabled(),
        loaded(),
        GATE_PATCHED.load(Acquire),
        GATE_MISSING.load(Acquire),
        GATE_REJECTED.load(Acquire),
        GATE_MAX_GENERATED.load(Acquire),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mfg_status_requires_the_backend_owner() {
        let mut status = Status { size: 64, version: 1, backend_owner: 1, ..Status::default() };
        assert!(status.active());
        status.duplicate_suppressed = 1;
        assert!(!status.active());
        status.duplicate_suppressed = 0;
        status.backend_owner = 0;
        assert!(!status.active());
        status.backend_owner = 1;
        status.version = 0;
        assert!(!status.active());
    }

    #[test]
    fn observe_rejects_null_module() {
        assert!(!observe(std::ptr::null_mut(), "null.dll"));
    }

    fn build_test_pe(sections: &[(u32, u32, &[u8])], size_of_image: u32) -> Vec<u8> {
        let mut img = vec![0u8; size_of_image as usize];
        img[0..2].copy_from_slice(&IMAGE_DOS_SIGNATURE.to_le_bytes());
        let nt: usize = 0x80;
        img[0x3C..0x40].copy_from_slice(&(nt as u32).to_le_bytes());
        img[nt..nt + 4].copy_from_slice(&IMAGE_NT_SIGNATURE.to_le_bytes());
        img[nt + 4..nt + 6].copy_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
        img[nt + 6..nt + 8].copy_from_slice(&(sections.len() as u16).to_le_bytes());
        let opt_size: u16 = 0xF0;
        img[nt + 20..nt + 22].copy_from_slice(&opt_size.to_le_bytes());
        let opt = nt + 24;
        img[opt..opt + 2].copy_from_slice(&IMAGE_NT_OPTIONAL_HDR64_MAGIC.to_le_bytes());
        img[opt + 56..opt + 60].copy_from_slice(&size_of_image.to_le_bytes());
        img[opt + 60..opt + 64].copy_from_slice(&0x400u32.to_le_bytes());
        let sec_table = opt + usize::from(opt_size);
        for (i, &(rva, chars, bytes)) in sections.iter().enumerate() {
            let s = sec_table + i * 40;
            let vsize = bytes.len() as u32;
            img[s + 8..s + 12].copy_from_slice(&vsize.to_le_bytes());
            img[s + 12..s + 16].copy_from_slice(&rva.to_le_bytes());
            img[s + 16..s + 20].copy_from_slice(&vsize.to_le_bytes());
            img[s + 36..s + 40].copy_from_slice(&chars.to_le_bytes());
            img[rva as usize..rva as usize + bytes.len()].copy_from_slice(bytes);
        }
        img
    }

    fn scan_pe_bytes(image: &[u8], seh_ok: bool) -> GateScanResult {
        let layout = parse_pe_layout(image).expect("valid test PE");
        let slices: Vec<ExecSlice<'_>> = layout
            .exec_sections
            .iter()
            .map(|sec| ExecSlice {
                rva: sec.rva,
                bytes: &image[sec.rva as usize..sec.rva as usize + sec.size as usize],
            })
            .collect();
        scan_and_validate_gate(
            &slices,
            layout.size_of_image,
            |target_rva| {
                let s = image.get(target_rva as usize..target_rva as usize + 4)?;
                Some([s[0], s[1], s[2], s[3]])
            },
            |_, _| seh_ok,
        )
    }

    fn gate_bytes_with(patched: bool, disp32: i32, max_gen: u8) -> [u8; 13] {
        let jcc = if patched { GATE_PATCHED_JMP } else { GATE_ORIG_JCC };
        let d = disp32.to_le_bytes();
        [
            0x84, 0xd2,
            jcc[0], jcc[1],
            d[0], d[1], d[2], d[3],
            0xbe, max_gen, 0x00, 0x00, 0x00,
        ]
    }

    #[test]
    fn unique_v310_4x_and_6x_gates_resolve_cleanly_and_reject_invalid() {
        let mut text = vec![0x90u8; 0x400];
        let gate_off = 0x40usize;
        text[gate_off..gate_off + 13].copy_from_slice(&gate_bytes_with(false, 0x0103, 5));
        text[gate_off + 8 + 0x0103..gate_off + 12 + 0x0103].copy_from_slice(&GATE_TARGET_CMP_R8D_1);
        let pe = build_test_pe(&[(0x1000, IMAGE_SCN_MEM_EXECUTE, &text)], 0x2000);
        assert_eq!(
            scan_pe_bytes(&pe, true),
            GateScanResult::Found(GateCandidate {
                rva: 0x1040,
                patch_rva: 0x1042,
                disp32: 0x0103,
                target_rva: 0x1040 + 8 + 0x0103,
                kind: GateKind::Unpatched,
                max_gen: 5,
            })
        );
        assert!(matches!(scan_pe_bytes(&pe, false), GateScanResult::Invalid(_)));

        let mut dup = text.clone();
        dup[0x200..0x200 + 13].copy_from_slice(&gate_bytes_with(false, 0x0103, 5));
        let pe_dup = build_test_pe(&[(0x1000, IMAGE_SCN_MEM_EXECUTE, &dup)], 0x2000);
        assert_eq!(scan_pe_bytes(&pe_dup, true), GateScanResult::Ambiguous(2));
    }

    #[test]
    fn effective_cap_respects_architecture_and_unlock_outcomes() {
        assert_eq!(effective_max_generated_with(1, Arch::Ada, false, false, false, false, false, 5), 1);
        assert_eq!(effective_max_generated_with(1, Arch::Ada, true, false, true, false, false, 5), 5);
        assert_eq!(effective_max_generated_with(1, Arch::Ada, true, false, true, false, false, 3), 3);
        assert_eq!(effective_max_generated_with(3, Arch::Ada, true, false, false, true, false, 5), 1);
        assert_eq!(effective_max_generated_with(5, Arch::Blackwell, false, false, false, false, false, 5), 5);
        assert_eq!(effective_max_generated_with(1, Arch::AmpereTuring, true, true, false, false, false, 5), 5);
    }
}
