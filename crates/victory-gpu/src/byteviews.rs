//! Buffer shader resource views by byte offset (`ID3D12Device15`) with a
//! 4 GiB element-view guard for drivers/devices that do not support them.
//!
//! `ID3D12Device::CreateShaderResourceView` places a buffer view by element
//! and, on Microsoft's runtime, takes none that ends past the buffer's
//! first 4 GiB: it removes the device (`DXGI_ERROR_INVALID_CALL`), with or
//! without the debug layer, for raw, typed and structured views alike
//! (measured on D3D12Core 10.0.26100.9278 and Agility SDK 1.620.2: a raw view
//! ending at `0xFFFFFFC0` succeeds, `0xFFFFFFF0` removes the device; UAVs are
//! not held to it; Wine `vkd3d-proton` takes any).
//!
//! `ID3D12Device15::TryCreateShaderResourceView` with
//! `D3D12_SRV_DIMENSION_BUFFER_BYTE_OFFSET` places the view by a 64-bit byte
//! offset and size, works past 4 GiB, and returns an `HRESULT` error instead
//! of removing the device. Where `D3D12_OPTIONS22.CreateByteOffsetViewsSupported`
//! and `ID3D12Device15` are supported (RDNA 3/4 with modern Agility SDK), every
//! buffer SRV uses byte offsets; on devices without it (AMD RDNA 2, older
//! runtimes), views past 4 GiB become null SRVs instead of removing the device.
//!
//! `VICTORY_BYTE_VIEWS=0` disables byte-offset SRVs and forces element views.

#![cfg(windows)]

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// `ID3D12Device15`.
const DEVICE15: GUID = GUID::from_u128(0x76cff76f_1e9b_4450_8cdc_34f1af788e5b);
/// `D3D12_FEATURE_D3D12_OPTIONS22`.
const OPTIONS22: D3D12_FEATURE = D3D12_FEATURE(65);
/// `D3D12_SRV_DIMENSION_BUFFER_BYTE_OFFSET`.
const BYTE_OFFSET: D3D12_SRV_DIMENSION = D3D12_SRV_DIMENSION(12);
/// Last byte offset allowed for element-addressed buffer SRVs on Windows D3D12.
const LIMIT: u64 = 0xFFFF_FFC0;

/// `D3D12_SHADER_RESOURCE_VIEW_DESC` laid out for `D3D12_BUFFER_SRV_BYTE_OFFSET`.
#[repr(C)]
struct Desc {
    format: DXGI_FORMAT,
    dimension: D3D12_SRV_DIMENSION,
    mapping: u32,
    offset: u64,
    size: u64,
    stride: u32,
    flags: D3D12_BUFFER_SRV_FLAGS,
}
const _: () = assert!(size_of::<Desc>() == size_of::<D3D12_SHADER_RESOURCE_VIEW_DESC>());

type TryCreate = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    *const Desc,
    D3D12_CPU_DESCRIPTOR_HANDLE,
) -> HRESULT;

struct ByOffset {
    device: IUnknown,
    create: TryCreate,
}
// SAFETY: D3D12 device interfaces are free-threaded.
unsafe impl Send for ByOffset {}
// SAFETY: D3D12 device interfaces are free-threaded.
unsafe impl Sync for ByOffset {}

fn by_offset(device: &ID3D12Device) -> Option<&'static ByOffset> {
    static BY_OFFSET: OnceLock<Option<ByOffset>> = OnceLock::new();
    BY_OFFSET
        .get_or_init(|| {
            if std::env::var("VICTORY_BYTE_VIEWS")
                .is_ok_and(|v| matches!(v.trim(), "0" | "off"))
            {
                tracing::info!(
                    "buffer views by byte offset: off (VICTORY_BYTE_VIEWS=0), every buffer view is made by element"
                );
                return None;
            }
            let mut options = [0i32; 4];
            // SAFETY: writes `D3D12_FEATURE_DATA_D3D12_OPTIONS22` (16 bytes).
            let asked = unsafe {
                device.CheckFeatureSupport(
                    OPTIONS22,
                    options.as_mut_ptr().cast(),
                    size_of_val(&options) as u32,
                )
            };
            let supported = asked.is_ok() && options[1] != 0;
            let mut raw: *mut c_void = std::ptr::null_mut();
            // SAFETY: live device; `raw` receives a new COM reference on success.
            let device15 = unsafe { device.query(&DEVICE15, &mut raw) }
                .ok()
                .ok()
                .filter(|()| !raw.is_null())
                // SAFETY: wraps the COM reference acquired by `query`.
                .map(|()| unsafe { IUnknown::from_raw(raw) });
            tracing::info!(
                device15 = device15.is_some(),
                asked = ?asked.as_ref().err(),
                supported,
                "buffer views by byte offset (ID3D12Device15, D3D12_OPTIONS22)"
            );
            let device = device15.filter(|_| supported)?;
            // `ID3D12Device15` appends `RegisterTrimNotificationCallback`,
            // `UnregisterTrimNotificationCallback`, then `TryCreateShaderResourceView`
            // after `ID3D12Device14`'s vtable entries.
            let index = size_of::<ID3D12Device14_Vtbl>() / size_of::<usize>() + 2;
            // SAFETY: `ID3D12Device15` vtable contains at least `index + 1` function pointers.
            let create = unsafe { *(*device.as_raw().cast::<*const TryCreate>()).add(index) };
            Some(ByOffset { device, create })
        })
        .as_ref()
}

pub(crate) fn exceeds_element_limit(
    first: u64,
    count: u32,
    element: u64,
    on_wine: bool,
) -> bool {
    element > 0
        && !on_wine
        && first
            .saturating_add(u64::from(count))
            .saturating_mul(element)
            > LIMIT
}

/// Creates buffer SRV `desc` of `buffer` into `at`: using `TryCreateShaderResourceView`
/// when `ID3D12Device15` supports byte-offset views, else element views with a 4 GiB
/// Windows D3D12 null guard.
pub(crate) fn srv(
    device: &ID3D12Device,
    buffer: &ID3D12Resource,
    desc: &D3D12_SHADER_RESOURCE_VIEW_DESC,
    element: u64,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    let Some(by_offset) = by_offset(device).filter(|_| element > 0) else {
        // SAFETY: callers only pass buffer SRVs (`D3D12_SRV_DIMENSION_BUFFER`).
        let view = unsafe { desc.Anonymous.Buffer };
        if exceeds_element_limit(
            view.FirstElement,
            view.NumElements,
            element,
            crate::resource::on_wine(),
        ) {
            let end = view
                .FirstElement
                .saturating_add(u64::from(view.NumElements))
                .saturating_mul(element);
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                tracing::warn!(
                    end = format_args!("{end:#x}"),
                    first = view.FirstElement,
                    count = view.NumElements,
                    element,
                    "buffer view by element ending past 4 GiB (no byte offset views on this device): made null (said once)"
                );
            });
            // SAFETY: null descriptor of matching layout into our own CPU heap slot.
            unsafe {
                device.CreateShaderResourceView(None::<&ID3D12Resource>, Some(desc), at);
            }
            return;
        }
        // SAFETY: live resource and our own CPU descriptor heap slot.
        unsafe { device.CreateShaderResourceView(buffer, Some(desc), at) };
        return;
    };
    // SAFETY: callers only pass buffer SRVs (`D3D12_SRV_DIMENSION_BUFFER`).
    let view = unsafe { desc.Anonymous.Buffer };
    let by_bytes = Desc {
        format: desc.Format,
        dimension: BYTE_OFFSET,
        mapping: desc.Shader4ComponentMapping,
        offset: view.FirstElement.saturating_mul(element),
        size: u64::from(view.NumElements).saturating_mul(element),
        stride: view.StructureByteStride,
        flags: view.Flags,
    };
    // SAFETY: live `ID3D12Device15`, live buffer, valid `Desc`, and our own heap slot.
    let made = unsafe {
        (by_offset.create)(
            by_offset.device.as_raw(),
            buffer.as_raw(),
            &by_bytes,
            at,
        )
    };
    if made.is_err() {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                error = %windows::core::Error::from(made),
                format = desc.Format.0,
                offset = format_args!("{:#x}", by_bytes.offset),
                size = format_args!("{:#x}", by_bytes.size),
                stride = by_bytes.stride,
                flags = by_bytes.flags.0,
                "buffer view by byte offset: refused, leaving slot unchanged (said once)"
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{LIMIT, exceeds_element_limit};

    #[test]
    fn element_limit_flags_views_past_4_gib_on_windows_only() {
        assert!(!exceeds_element_limit(0, (LIMIT / 4) as u32, 4, false));
        assert!(exceeds_element_limit(0, (LIMIT / 4) as u32 + 12, 4, false));
        assert!(!exceeds_element_limit(0, (LIMIT / 4) as u32 + 12, 4, true));
        assert!(!exceeds_element_limit(u64::MAX, 1, 0, false));
        assert!(exceeds_element_limit(u64::MAX, u32::MAX, 16, false));
    }
}
