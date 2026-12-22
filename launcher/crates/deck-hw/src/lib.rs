//! Cross-platform hardware detection (DXGI/Win32 on Windows, sysfs/procfs on Linux).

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareSpecs {
    pub gpu_name: String,
    pub gpu_vendor: GpuVendor,
    pub vram_mb: u64,
    pub ram_mb: u64,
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
                vram_mb: 8192,
                ram_mb: 16384,
                cpu_brand: "Unknown CPU".into(),
                logical_cpus,
                cpu_mhz: None,
                has_avx2,
                os_label: std::env::consts::OS.into(),
                is_hyprland,
                nvidia_shader_heap_mb: None,
            }
        }
    }

    pub fn vram_gb(&self) -> f32 {
        self.vram_mb as f32 / 1024.0
    }

    pub fn needs_nv_heap_fix(&self) -> bool {
        self.gpu_vendor == GpuVendor::Nvidia
            && self.nvidia_shader_heap_mb.unwrap_or(512) < 1024
            && cfg!(target_os = "windows")
    }
}

#[cfg(target_os = "windows")]
fn detect_windows(logical_cpus: usize, has_avx2: bool, is_hyprland: bool) -> HardwareSpecs {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut ram_mb = 16384u64;
    // SAFETY: MEMORYSTATUSEX is plain-old-data with `dwLength` initialized.
    unsafe {
        let mut mem: MEMORYSTATUSEX = std::mem::zeroed();
        mem.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut mem) != 0 {
            ram_mb = mem.ullTotalPhys / (1024 * 1024);
        }
    }

    let mut best_name = "DirectX 12 GPU".to_string();
    let mut best_vendor = GpuVendor::Unknown;
    let mut best_vram = 0u64;

    // SAFETY: Standard DXGI factory enumeration via `windows` COM wrappers (auto-released on drop).
    unsafe {
        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            let mut idx = 0u32;
            while let Ok(adapter) = factory.EnumAdapters1(idx) {
                if let Ok(desc) = adapter.GetDesc1() {
                    let is_sw = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
                    let vram = (desc.DedicatedVideoMemory as u64) / (1024 * 1024);
                    if !is_sw && vram > best_vram {
                        best_vram = vram;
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
    let cpu_brand = cpu_brand.unwrap_or_else(|| format!("{logical_cpus}-thread x86-64"));
    let nvidia_shader_heap_mb = if best_vendor == GpuVendor::Nvidia {
        Some(512) // Conservative prompt until `victory.exe nv-profile --status` verifies live DRS.
    } else {
        None
    };

    HardwareSpecs {
        gpu_name: best_name,
        gpu_vendor: best_vendor,
        vram_mb: best_vram.max(1024),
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
        .unwrap_or(16384);

    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let cpu_brand = cpuinfo
        .lines()
        .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim() == "model name"))
        .map(|(_, v)| v.trim().to_string())
        .unwrap_or_else(|| format!("{logical_cpus}-thread Linux CPU"));
    let cpu_mhz = cpuinfo
        .lines()
        .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim() == "cpu MHz"))
        .and_then(|(_, v)| v.trim().parse::<f32>().ok())
        .map(|f| f.round() as u32);

    let mut gpu_vendor = GpuVendor::Unknown;
    let mut vram_mb = 8192u64;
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
