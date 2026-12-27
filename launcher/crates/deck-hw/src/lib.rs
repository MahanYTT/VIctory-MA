//! Cross-platform hardware detection (DXGI/Win32 on Windows, sysfs/procfs on Linux).
//!
//! Whatever could not be read stays `0` or empty and is shown as unknown. It is
//! never filled in with a plausible number: these are printed as this PC's.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
    Unknown,
}

impl GpuVendor {
    pub fn from_pci_id(id: u32) -> Self {
        match id {
            0x10DE => Self::Nvidia,
            0x1002 => Self::Amd,
            0x8086 => Self::Intel,
            _ => Self::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Nvidia => "NVIDIA",
            Self::Amd => "AMD",
            Self::Intel => "Intel",
            Self::Unknown => "GPU",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NvidiaTier {
    /// Blackwell (RTX 50xx / RTX PRO Blackwell): DLSS, RR, NR, Reflex 2, DLSS-G & 3x/4x MFG.
    Rtx50,
    /// Ada Lovelace (RTX 40xx / Ada workstation): DLSS, RR, NR, Reflex 2, native 2x DLSS-G.
    Rtx40,
    /// Ampere (RTX 30xx / RTX A-series): DLSS, RR, NR, Reflex, FSR/XeSS or INT8 FG.
    Rtx30,
    /// Turing (RTX 20xx / Quadro RTX): DLSS, RR, NR, Reflex, FSR/XeSS or INT8 FG.
    Rtx20,
    /// Other RTX card whose exact generation could not be parsed.
    RtxOther,
    /// Non-RTX NVIDIA GPU (GTX, MX, GT): Reflex & driver profile only, no DLSS/RR/NR.
    GtxOrOther,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareSpecs {
    pub gpu_name: String,
    pub gpu_vendor: GpuVendor,
    /// Dedicated video memory; `0` when unknown.
    pub vram_mb: u64,
    /// Installed memory; `0` when unknown.
    pub ram_mb: u64,
    /// Empty when unknown.
    pub cpu_brand: String,
    pub logical_cpus: usize,
    pub cpu_mhz: Option<u32>,
    pub has_avx2: bool,
    pub os_label: String,
    pub is_hyprland: bool,
    /// `Some(mb)` on NVIDIA Windows hosts if `0x001ABC0F` shader heap value is detectable.
    pub nvidia_shader_heap_mb: Option<u32>,
}

impl HardwareSpecs {
    pub fn detect() -> Self {
        let logical_cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(8);

        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        let has_avx2 = is_x86_feature_detected!("avx2");
        #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
        let has_avx2 = false;

        let is_hyprland = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some();

        #[cfg(target_os = "windows")]
        {
            detect_windows(logical_cpus, has_avx2, is_hyprland)
        }

        #[cfg(target_os = "linux")]
        {
            detect_linux(logical_cpus, has_avx2, is_hyprland)
        }

        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        {
            Self {
                gpu_name: "Unknown GPU".into(),
                gpu_vendor: GpuVendor::Unknown,
                vram_mb: 0,
                ram_mb: 0,
                cpu_brand: String::new(),
                logical_cpus,
                cpu_mhz: None,
                has_avx2,
                os_label: std::env::consts::OS.into(),
                is_hyprland,
                nvidia_shader_heap_mb: None,
            }
        }
    }

    /// GPU name without the vendor boilerplate.
    pub fn gpu_short(&self) -> String {
        trim_name(&self.gpu_name, &["NVIDIA GeForce ", "NVIDIA ", "AMD ", "Intel "])
    }

    /// CPU name without the vendor, core-count and clock boilerplate.
    pub fn cpu_short(&self) -> String {
        if self.cpu_brand.is_empty() {
            return "Unknown CPU".into();
        }
        trim_name(&self.cpu_brand, &["AMD ", "Intel ", "12th Gen Intel ", "13th Gen Intel ", "11th Gen Intel "])
    }

    pub fn vram_label(&self) -> Option<String> {
        size_label(self.vram_mb)
    }

    pub fn ram_label(&self) -> Option<String> {
        size_label(self.ram_mb)
    }

    pub fn needs_nv_heap_fix(&self) -> bool {
        self.gpu_vendor == GpuVendor::Nvidia
            && self.nvidia_shader_heap_mb.unwrap_or(512) < 1024
            && cfg!(target_os = "windows")
    }

    pub fn is_nvidia(&self) -> bool {
        self.gpu_vendor == GpuVendor::Nvidia
    }

    pub fn is_amd(&self) -> bool {
        self.gpu_vendor == GpuVendor::Amd
    }

    pub fn is_intel(&self) -> bool {
        self.gpu_vendor == GpuVendor::Intel
    }

    /// Parses NVIDIA GPU generation from the DXGI adapter name (`None` on non-NVIDIA GPUs).
    pub fn nvidia_tier(&self) -> Option<NvidiaTier> {
        if self.gpu_vendor != GpuVendor::Nvidia {
            return None;
        }
        Some(parse_nvidia_tier(&self.gpu_name))
    }

    /// True on discrete/integrated Intel Arc GPUs (supports XeSS-FG 2x-4x).
    pub fn is_intel_arc(&self) -> bool {
        self.gpu_vendor == GpuVendor::Intel
            && self.gpu_name.to_ascii_lowercase().contains("arc")
    }

    /// DLSS Super Resolution requires an NVIDIA RTX GPU (Tensor cores).
    pub fn supports_dlss(&self) -> bool {
        matches!(
            self.nvidia_tier(),
            Some(
                NvidiaTier::Rtx50
                    | NvidiaTier::Rtx40
                    | NvidiaTier::Rtx30
                    | NvidiaTier::Rtx20
                    | NvidiaTier::RtxOther
            )
        )
    }

    /// DLSS Ray Reconstruction requires an NVIDIA RTX GPU.
    pub fn supports_ray_reconstruction(&self) -> bool {
        self.supports_dlss()
    }

    /// Neural Rendering (DLSS 5) requires an NVIDIA RTX GPU.
    pub fn supports_neural_rendering(&self) -> bool {
        self.supports_dlss()
    }

    /// NVIDIA Reflex is supported on NVIDIA GTX and RTX GPUs (never AMD/Intel).
    pub fn supports_reflex(&self) -> bool {
        self.is_nvidia()
    }

    /// Reflex 2 Frame Warp requires an NVIDIA RTX GPU.
    pub fn supports_frame_warp(&self) -> bool {
        self.supports_dlss()
    }

    /// Native NVIDIA DLSS Frame Generation (Ada RTX 40+ and Blackwell RTX 50+).
    pub fn supports_dlss_fg(&self) -> bool {
        matches!(self.nvidia_tier(), Some(NvidiaTier::Rtx50 | NvidiaTier::Rtx40))
    }

    /// Native NVIDIA DLSS Multi-Frame Generation (3x/4x) requires RTX 50 series.
    pub fn supports_dlss_mfg(&self) -> bool {
        matches!(self.nvidia_tier(), Some(NvidiaTier::Rtx50))
    }

    /// AMD Radeon Anti-Lag 2 is AMD Radeon GPUs only.
    pub fn supports_antilag2(&self) -> bool {
        self.is_amd()
    }

    /// NVIDIA driver profile (`nv-profile`) applies to NVIDIA GPUs only.
    pub fn supports_nv_driver_profile(&self) -> bool {
        self.is_nvidia()
    }

    /// Highest frame-generation multiplier this hardware can produce.
    ///
    /// - RTX 50 series: 4x (DLSS MFG)
    /// - RTX 20/30/40 series: 2x (4x when a custom MFG unlocker DLL is configured)
    /// - Intel Arc: 4x (XeSS-FG 2x-4x)
    /// - AMD Radeon RX / NVIDIA GTX / other: 2x (FSR 3 / XeSS 2x)
    pub fn max_fg_mult(&self, mfg_unlocker_present: bool) -> u8 {
        match self.gpu_vendor {
            GpuVendor::Nvidia => match self.nvidia_tier() {
                Some(NvidiaTier::Rtx50) => 4,
                Some(
                    NvidiaTier::Rtx40
                    | NvidiaTier::Rtx30
                    | NvidiaTier::Rtx20
                    | NvidiaTier::RtxOther,
                ) if mfg_unlocker_present => 4,
                _ => 2,
            },
            GpuVendor::Amd => 2,
            GpuVendor::Intel => {
                if self.is_intel_arc() {
                    4
                } else {
                    2
                }
            }
            GpuVendor::Unknown => 2,
        }
    }

    /// Best default upscaler backend for this GPU.
    pub fn default_upscaler_str(&self) -> &'static str {
        if self.supports_dlss() {
            "dlss"
        } else if self.is_intel() {
            "xess"
        } else {
            "fsr"
        }
    }
}

fn parse_nvidia_tier(name: &str) -> NvidiaTier {
    let lower = name.to_ascii_lowercase();
    if !lower.contains("rtx") && !lower.contains("blackwell") {
        return NvidiaTier::GtxOrOther;
    }
    if lower.contains("blackwell") {
        return NvidiaTier::Rtx50;
    }
    if lower.contains("ada") {
        return NvidiaTier::Rtx40;
    }
    // Extract 4-digit model numbers after "rtx" (e.g. "rtx 5070 ti", "rtx a4000", "rtx 4090").
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        if token.len() == 4
            && token.bytes().all(|b| b.is_ascii_digit())
            && let Ok(model) = token.parse::<u32>()
        {
            return match model {
                5000..=5999 => NvidiaTier::Rtx50,
                4000..=4999 => NvidiaTier::Rtx40,
                3000..=3999 => NvidiaTier::Rtx30,
                2000..=2999 => NvidiaTier::Rtx20,
                _ => NvidiaTier::RtxOther,
            };
        }
        if token.starts_with('a')
            && token.len() == 5
            && token[1..].bytes().all(|b| b.is_ascii_digit())
        {
            return NvidiaTier::Rtx30;
        }
    }
    if lower.contains("quadro rtx") || lower.contains("titan rtx") {
        return NvidiaTier::Rtx20;
    }
    NvidiaTier::RtxOther
}

fn trim_name(full: &str, vendors: &[&str]) -> String {
    let plain = full.replace("(R)", "").replace("(TM)", "").replace("(tm)", "");
    let plain = plain.split(" @ ").next().unwrap_or(&plain);
    let mut words: Vec<&str> = plain.split_whitespace().collect();
    if words.last() == Some(&"Processor") {
        words.pop();
    }
    if words.last().is_some_and(|w| w.ends_with("-Core")) {
        words.pop();
    }
    if words.last() == Some(&"CPU") {
        words.pop();
    }
    let joined = words.join(" ");
    let short = vendors.iter().filter_map(|v| joined.strip_prefix(v)).min_by_key(|s| s.len());
    short.map_or_else(|| joined.clone(), str::to_owned)
}

/// Memory as sold: a "32 GB" machine reports 31.7 GiB usable and a "12 GB" card
/// 11.99, so whole sizes round and small ones keep a decimal.
fn size_label(mb: u64) -> Option<String> {
    let gb = mb as f64 / 1024.0;
    match mb {
        0 => None,
        1..1024 => Some(format!("{mb} MB")),
        1024..4096 => Some(format!("{gb:.1} GB")),
        _ => Some(format!("{gb:.0} GB")),
    }
}

#[cfg(target_os = "windows")]
fn detect_windows(logical_cpus: usize, has_avx2: bool, is_hyprland: bool) -> HardwareSpecs {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut ram_mb = 0u64;
    // SAFETY: MEMORYSTATUSEX is plain-old-data with `dwLength` initialized.
    unsafe {
        let mut mem: MEMORYSTATUSEX = std::mem::zeroed();
        mem.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut mem) != 0 {
            ram_mb = mem.ullTotalPhys / (1024 * 1024);
        }
    }

    let mut best_name = "Unknown GPU".to_string();
    let mut best_vendor = GpuVendor::Unknown;
    let mut best_vram = None::<u64>;

    // SAFETY: Standard DXGI factory enumeration via `windows` COM wrappers (auto-released on drop).
    unsafe {
        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            let mut idx = 0u32;
            while let Ok(adapter) = factory.EnumAdapters1(idx) {
                if let Ok(desc) = adapter.GetDesc1() {
                    let is_sw = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
                    let vram = (desc.DedicatedVideoMemory as u64) / (1024 * 1024);
                    if !is_sw && best_vram.is_none_or(|best| vram > best) {
                        best_vram = Some(vram);
                        best_vendor = GpuVendor::from_pci_id(desc.VendorId);
                        let end = desc
                            .Description
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(desc.Description.len());
                        best_name = String::from_utf16_lossy(&desc.Description[..end])
                            .trim()
                            .to_string();
                    }
                }
                idx += 1;
            }
        }
    }

    let (cpu_brand, cpu_mhz) = read_win_cpu_info();
    let cpu_brand = cpu_brand.unwrap_or_default();
    // Left unknown until the host supplies a live DRS query via `LaunchHost::nv_heap_mb`.
    let nvidia_shader_heap_mb = None;

    HardwareSpecs {
        gpu_name: best_name,
        gpu_vendor: best_vendor,
        vram_mb: best_vram.unwrap_or(0),
        ram_mb,
        cpu_brand,
        logical_cpus,
        cpu_mhz,
        has_avx2,
        os_label: "Windows".into(),
        is_hyprland,
        nvidia_shader_heap_mb,
    }
}

#[cfg(target_os = "windows")]
fn read_win_cpu_info() -> (Option<String>, Option<u32>) {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegCloseKey,
        RegGetValueW, RegOpenKeyExW,
    };

    let subkey: Vec<u16> = "HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0\0"
        .encode_utf16()
        .collect();
    let val_name: Vec<u16> = "ProcessorNameString\0".encode_utf16().collect();
    let val_mhz: Vec<u16> = "~MHz\0".encode_utf16().collect();
    // SAFETY: Read-only registry lookup with properly null-terminated UTF-16 strings.
    unsafe {
        let mut hkey: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return (None, None);
        }
        let mut buf = [0u16; 128];
        let mut bytes = (buf.len() * 2) as u32;
        let ok_name = RegGetValueW(
            hkey,
            std::ptr::null(),
            val_name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut _,
            &mut bytes,
        );
        let brand = if ok_name == 0 {
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Some(String::from_utf16_lossy(&buf[..end]).trim().to_string())
        } else {
            None
        };

        let mut mhz: u32 = 0;
        let mut mhz_bytes = std::mem::size_of::<u32>() as u32;
        let ok_mhz = RegGetValueW(
            hkey,
            std::ptr::null(),
            val_mhz.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            &mut mhz as *mut _ as *mut _,
            &mut mhz_bytes,
        );
        RegCloseKey(hkey);
        (brand, if ok_mhz == 0 && mhz > 500 { Some(mhz) } else { None })
    }
}

#[cfg(target_os = "linux")]
fn detect_linux(logical_cpus: usize, has_avx2: bool, is_hyprland: bool) -> HardwareSpecs {
    let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let ram_mb = meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kb| kb.parse::<u64>().ok())
        .map(|kb| kb / 1024)
        .unwrap_or(0);

    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let cpu_brand = cpuinfo
        .lines()
        .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim() == "model name"))
        .map(|(_, v)| v.trim().to_string())
        .unwrap_or_default();
    let cpu_mhz = cpuinfo
        .lines()
        .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim() == "cpu MHz"))
        .and_then(|(_, v)| v.trim().parse::<f32>().ok())
        .map(|f| f.round() as u32);

    let mut gpu_vendor = GpuVendor::Unknown;
    let mut vram_mb = 0u64;
    if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
        for entry in entries.flatten() {
            let dev = entry.path().join("device");
            if let Ok(v) = std::fs::read_to_string(dev.join("vendor")) {
                let parsed = u32::from_str_radix(v.trim().trim_start_matches("0x"), 16).unwrap_or(0);
                let vendor = GpuVendor::from_pci_id(parsed);
                if vendor != GpuVendor::Unknown {
                    gpu_vendor = vendor;
                    if let Ok(bytes) = std::fs::read_to_string(dev.join("mem_info_vram_total")) {
                        if let Ok(b) = bytes.trim().parse::<u64>() {
                            vram_mb = b / (1024 * 1024);
                        }
                    }
                    break;
                }
            }
        }
    }

    HardwareSpecs {
        gpu_name: format!("{} Linux GPU", gpu_vendor.label()),
        gpu_vendor,
        vram_mb,
        ram_mb,
        cpu_brand,
        logical_cpus,
        cpu_mhz,
        has_avx2,
        os_label: "Linux (Proton/umu)".into(),
        is_hyprland,
        nvidia_shader_heap_mb: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_lose_boilerplate_but_not_the_model() {
        let gpu = |n: &str| trim_name(n, &["NVIDIA GeForce ", "NVIDIA ", "AMD ", "Intel "]);
        assert_eq!(gpu("NVIDIA GeForce RTX 5070 Ti Laptop GPU"), "RTX 5070 Ti Laptop GPU");
        assert_eq!(gpu("AMD Radeon RX 7900 XTX"), "Radeon RX 7900 XTX");
        assert_eq!(gpu("Intel(R) Arc(TM) A770 Graphics"), "Arc A770 Graphics");
        assert_eq!(gpu("NVIDIA RTX A2000"), "RTX A2000");
        let cpu = |n: &str| trim_name(n, &["AMD ", "Intel ", "13th Gen Intel "]);
        assert_eq!(cpu("AMD Ryzen 9 9955HX3D 16-Core Processor"), "Ryzen 9 9955HX3D");
        assert_eq!(cpu("Intel(R) Core(TM) i7-9700K CPU @ 3.60GHz"), "Core i7-9700K");
        assert_eq!(cpu("13th Gen Intel(R) Core(TM) i5-13600K"), "Core i5-13600K");
    }

    #[test]
    fn unknown_sizes_are_not_given_a_number() {
        assert_eq!(size_label(0), None);
        assert_eq!(size_label(128).as_deref(), Some("128 MB"));
        assert_eq!(size_label(12_282).as_deref(), Some("12 GB"));
        assert_eq!(size_label(32_490).as_deref(), Some("32 GB"));
        assert_eq!(size_label(2048).as_deref(), Some("2.0 GB"));
    }

    fn specs(vendor: GpuVendor, name: &str) -> HardwareSpecs {
        HardwareSpecs {
            gpu_name: name.into(),
            gpu_vendor: vendor,
            vram_mb: 16_384,
            ram_mb: 32_768,
            cpu_brand: "Test CPU".into(),
            logical_cpus: 16,
            cpu_mhz: Some(4000),
            has_avx2: true,
            os_label: "Windows".into(),
            is_hyprland: false,
            nvidia_shader_heap_mb: None,
        }
    }

    #[test]
    fn gpu_capability_matrix_matches_vendor_and_architecture() {
        // AMD RX cards must never advertise DLSS, RR, NR (DLSS 5), Reflex, or 3x/4x MFG.
        for name in ["AMD Radeon RX 9070 XT", "AMD Radeon RX 7900 XTX", "AMD Radeon RX 6700 XT"] {
            let hw = specs(GpuVendor::Amd, name);
            assert!(hw.is_amd());
            assert!(!hw.supports_dlss(), "{name}");
            assert!(!hw.supports_ray_reconstruction(), "{name}");
            assert!(!hw.supports_neural_rendering(), "{name}");
            assert!(!hw.supports_reflex(), "{name}");
            assert!(!hw.supports_frame_warp(), "{name}");
            assert!(!hw.supports_nv_driver_profile(), "{name}");
            assert!(hw.supports_antilag2(), "{name}");
            assert_eq!(hw.max_fg_mult(false), 2, "{name}");
            assert_eq!(hw.max_fg_mult(true), 2, "{name}");
            assert_eq!(hw.default_upscaler_str(), "fsr", "{name}");
        }

        // NVIDIA RTX 50 series gets everything NVIDIA including 4x MFG, never Anti-Lag 2.
        let rtx50 = specs(GpuVendor::Nvidia, "NVIDIA GeForce RTX 5070 Ti Laptop GPU");
        assert_eq!(rtx50.nvidia_tier(), Some(NvidiaTier::Rtx50));
        assert!(rtx50.supports_dlss() && rtx50.supports_ray_reconstruction() && rtx50.supports_neural_rendering());
        assert!(rtx50.supports_reflex() && rtx50.supports_frame_warp() && rtx50.supports_dlss_fg() && rtx50.supports_dlss_mfg());
        assert!(!rtx50.supports_antilag2());
        assert_eq!(rtx50.max_fg_mult(false), 4);
        assert_eq!(rtx50.default_upscaler_str(), "dlss");

        // RTX 40 series: 2x native DLSS-G, 4x only with unlocker.
        let rtx40 = specs(GpuVendor::Nvidia, "NVIDIA GeForce RTX 4070 SUPER");
        assert_eq!(rtx40.nvidia_tier(), Some(NvidiaTier::Rtx40));
        assert!(rtx40.supports_dlss_fg() && !rtx40.supports_dlss_mfg());
        assert_eq!(rtx40.max_fg_mult(false), 2);
        assert_eq!(rtx40.max_fg_mult(true), 4);

        // RTX 30 / 20 series: DLSS + RR + NR, no native DLSS-G, 2x via FSR/XeSS/INT8.
        let rtx30 = specs(GpuVendor::Nvidia, "NVIDIA GeForce RTX 3080");
        assert_eq!(rtx30.nvidia_tier(), Some(NvidiaTier::Rtx30));
        assert!(rtx30.supports_dlss() && !rtx30.supports_dlss_fg());
        assert_eq!(rtx30.max_fg_mult(false), 2);
        assert_eq!(specs(GpuVendor::Nvidia, "NVIDIA RTX A4000").nvidia_tier(), Some(NvidiaTier::Rtx30));
        assert_eq!(specs(GpuVendor::Nvidia, "NVIDIA GeForce RTX 2060").nvidia_tier(), Some(NvidiaTier::Rtx20));

        // NVIDIA GTX: Reflex + driver profile, NO DLSS/RR/NR/Frame Warp.
        let gtx = specs(GpuVendor::Nvidia, "NVIDIA GeForce GTX 1660 Ti");
        assert_eq!(gtx.nvidia_tier(), Some(NvidiaTier::GtxOrOther));
        assert!(!gtx.supports_dlss() && !gtx.supports_ray_reconstruction() && !gtx.supports_neural_rendering() && !gtx.supports_frame_warp());
        assert!(gtx.supports_reflex() && gtx.supports_nv_driver_profile());
        assert!(!gtx.supports_antilag2());
        assert_eq!(gtx.max_fg_mult(false), 2);
        assert_eq!(gtx.default_upscaler_str(), "fsr");

        // Intel Arc: XeSS default, up to 4x XeSS-FG, no NVIDIA/AMD features.
        let arc = specs(GpuVendor::Intel, "Intel(R) Arc(TM) B580 Graphics");
        assert!(arc.is_intel_arc());
        assert!(!arc.supports_dlss() && !arc.supports_reflex() && !arc.supports_antilag2());
        assert_eq!(arc.max_fg_mult(false), 4);
        assert_eq!(arc.default_upscaler_str(), "xess");

        // Intel non-Arc iGPU: XeSS default, 2x cap.
        let uhd = specs(GpuVendor::Intel, "Intel(R) UHD Graphics 770");
        assert!(!uhd.is_intel_arc());
        assert_eq!(uhd.max_fg_mult(false), 2);
        assert_eq!(uhd.default_upscaler_str(), "xess");
    }
}
