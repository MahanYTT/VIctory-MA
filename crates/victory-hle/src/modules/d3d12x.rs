//! `d3d12_xs.dll`: virtual memory setup, device creation, root signature
//! serialization. The device and everything it creates live in
//! `victory-gpu`.

use std::ffi::c_void;

use victory_gpu::device;
use victory_gpu::object::{HRESULT, Iid, Object};

use crate::{HleExport, HleModule};

/// Device creation; first hands the device the title's general allocator
/// (`XMemAlloc`, which honours the title's hooks) for resource memory.
extern "system" fn create_device(
    adapter: *const c_void,
    parameters: *const u32,
    iid: *const Iid,
    out: *mut *const Object,
) -> HRESULT {
    victory_gpu::resource::use_allocator(super::xmem::XMemAlloc, super::xmem::XMemFree);
    victory_gpu::on_failure(host_gpu_failed);
    device::create(adapter, parameters, iid, out)
}

fn format_host_gpu_failure(what: &str, shader_heap: Option<Option<u32>>) -> String {
    let mut msg = format!("VIctory-MA: host GPU failure: {what}");
    let is_device_removal = what.contains("0x887A0005")
        || what.contains("0x887A0006")
        || what.contains("0x887a0005")
        || what.contains("0x887a0006")
        || what.contains("device removed");
    if is_device_removal
        && let Some(heap_mb) = shader_heap
        && heap_mb.is_none_or(|mb| mb < 1024)
    {
        let cur = heap_mb.unwrap_or(512);
        msg.push_str(&format!(
            "\n  hint: NVIDIA shader heap is at {cur} MiB (driver default 512 MiB overflows around 80k+ pipelines and causes 0x887A0005 / 0x887A0006 device removals); run `victory.exe nv-profile --mb 2048` in an Administrator PowerShell/Terminal (or choose 2048 MiB in F10 / F1) and restart."
        ));
    }
    msg
}

/// A host GPU failure ends the run like a crash: reported to the crash log,
/// then the process ends as the console ends a title.
fn host_gpu_failed(what: &str) -> ! {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
    super::gameinput::shutdown();
    let report = format_host_gpu_failure(what, crate::settings::shader_heap());
    victory_loader::log_crash(&report);
    const DXGI_ERROR_DEVICE_REMOVED: u32 = 0x887A_0005;
    // SAFETY: ends our own process.
    unsafe { TerminateProcess(GetCurrentProcess(), DXGI_ERROR_DEVICE_REMOVED) };
    unreachable!("the process has ended")
}

/// Keeps the host's translations of the title's shaders in `dir` (a
/// folder of the cache) across runs, and its compiled pipelines in
/// `pipelines` (beside it, `<cache>/pipelines`, unless the user names
/// another folder: `VICTORY_PIPELINE_CACHE_DIR`).
pub fn use_shader_cache(dir: std::path::PathBuf, pipelines: std::path::PathBuf) {
    victory_gpu::pipeline::use_pipeline_cache(pipelines);
    victory_gpu::shader_cache::use_shader_cache(dir);
}

pub use victory_gpu::pipeline::{
    configure_graphics_pipeline_residency, render_phases_hooked, save_pipeline_cache, stacks_at_stall,
    wait_until_all_made,
};
/// Our own compiled shaders in place of translations, for the run's start and the offline
/// translator.
pub use victory_gpu::shader_replace;

/// Caps implicit swapchain sizing (used when no explicit resolution was requested)
/// so a high-res UI overlay plane does not inflate a default Series S swapchain to 4K.
pub fn set_default_present_cap(width: u32, height: u32) {
    victory_gpu::set_default_present_cap(width, height);
}

/// The title's watchdog heartbeat is at `at`: it is fed while the title's
/// threads wait for pipelines.
pub fn feed_watchdog_at(at: usize) {
    victory_gpu::pipeline::feed_watchdog_at(at);
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "d3d12x",
        dlls: &["d3d12_xs.dll"],
        exports: vec![
            HleExport {
                name: "D3D12ConfigureVirtualMemoryX",
                address: device::configure_virtual_memory as *const () as usize,
            },
            HleExport {
                name: "D3D12XboxCreateDevice",
                address: create_device as *const () as usize,
            },
            HleExport {
                name: "D3D12SerializeRootSignature",
                address: victory_gpu::root::serialize as *const () as usize,
            },
            HleExport {
                name: "D3D12SerializeVersionedRootSignature",
                address: victory_gpu::root::serialize_versioned as *const () as usize,
            },
            // The AMD upscaler's (Series S).
            HleExport {
                name: "D3D12CreateRootSignatureDeserializer",
                address: victory_gpu::root::create_deserializer as *const () as usize,
            },
            // A data import: the title reads the id at this address.
            HleExport {
                name: "IID_ID3D12Device",
                address: (&raw const device::IID) as usize,
            },
        ],
    }
}

/// Computes the experimental title-side HUD dimensions selected in settings.
pub use victory_gpu::hud_layout::{
    enable_live, selected_edges, selected_virtual_size, set_active_virtual_size, virtual_hud,
};

#[cfg(test)]
mod tests {
    use super::format_host_gpu_failure;

    #[test]
    fn device_removal_with_default_nvidia_shader_heap_appends_nvprofile_hint() {
        let out = format_host_gpu_failure(
            "host GPU device removed after 1 submissions sent ahead of 34 lists (0x887A0005)",
            Some(None),
        );
        assert!(out.starts_with("VIctory-MA: host GPU failure:"));
        assert!(out.contains("NVIDIA shader heap is at 512 MiB"));
        assert!(out.contains("victory.exe nv-profile --mb 2048"));
    }

    #[test]
    fn device_removal_with_2048_shader_heap_or_non_nvidia_omits_nvprofile_hint() {
        let configured = format_host_gpu_failure(
            "host GPU device removed (0x887A0005)",
            Some(Some(2048)),
        );
        assert!(!configured.contains("nv-profile"));

        let non_nvidia = format_host_gpu_failure(
            "host GPU device removed (0x887A0005)",
            None,
        );
        assert!(!non_nvidia.contains("nv-profile"));
    }
}
