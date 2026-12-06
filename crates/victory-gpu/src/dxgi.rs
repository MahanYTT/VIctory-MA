//! The DXGI side of the device: one adapter with one output, reached from
//! the device by interface query. Tables follow the PC interfaces' order
//! (IUnknown, the object methods, then each interface's methods).
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use crate::object::{
    self, ADAPTER, DXGI_DEVICE, E_INVALIDARG, FACTORY, HRESULT, Iid, MORE_DATA, NOT_FOUND, OUTPUT,
    Object, S_OK, Table, This, guid,
};

/// The DXGI device interfaces, base first (as on PC).
pub(crate) const DEVICE_IIDS: [Iid; 3] = [
    guid(
        0x54ec77fa,
        0x1377,
        0x44e6,
        [0x8c, 0x32, 0x88, 0xfd, 0x5f, 0x44, 0xc8, 0x4c],
    ),
    guid(
        0x77db970f,
        0x6276,
        0x48ba,
        [0xba, 0x28, 0x07, 0x01, 0x43, 0xb4, 0x39, 0x2c],
    ),
    guid(
        0x05008617,
        0xfbfd,
        0x4051,
        [0xa7, 0x90, 0x14, 0x48, 0x84, 0xb4, 0xf6, 0xa9],
    ),
];
const ADAPTER_IIDS: [Iid; 3] = [
    guid(
        0x2411e7e1,
        0x12ac,
        0x4ccf,
        [0xbd, 0x14, 0x97, 0x98, 0xe8, 0x53, 0x4d, 0xc0],
    ),
    guid(
        0x29038f61,
        0x3839,
        0x4626,
        [0x91, 0xfd, 0x08, 0x68, 0x79, 0x01, 0x1a, 0x05],
    ),
    guid(
        0x0aa1ae0a,
        0xfa0e,
        0x4b84,
        [0x86, 0x44, 0xe0, 0x5f, 0xf8, 0xe5, 0xac, 0xb5],
    ),
];
const FACTORY_IIDS: [Iid; 3] = [
    guid(
        0x7b7166ec,
        0x21c7,
        0x44ae,
        [0xb2, 0x1a, 0xc9, 0xae, 0x32, 0x1a, 0xe3, 0x69],
    ),
    guid(
        0x770aae78,
        0xf26f,
        0x4dba,
        [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87],
    ),
    guid(
        0x50c83a1c,
        0xe072,
        0x4c48,
        [0x87, 0xb0, 0x36, 0x30, 0xfa, 0x36, 0xa6, 0xd0],
    ),
];
const OUTPUT_IIDS: [Iid; 1] = [guid(
    0xae02eedb,
    0xc735,
    0x4690,
    [0x8d, 0x52, 0x5a, 0x8d, 0xc2, 0x02, 0x13, 0xaa],
)];

static DEVICE: Object = Object::new(&DEVICE_FUNCTIONS);
static ADAPTER_OBJECT: Object = Object::new(&ADAPTER_FUNCTIONS);
static FACTORY_OBJECT: Object = Object::new(&FACTORY_FUNCTIONS);
static OUTPUT_OBJECT: Object = Object::new(&OUTPUT_FUNCTIONS);

pub(crate) fn device() -> This {
    &DEVICE
}

/// `found` if `iid` is one of `known`.
fn query(kind: usize, iid: *const Iid, known: &[Iid], found: This, out: *mut This) -> HRESULT {
    object::answer(kind, iid, object::is(iid, known).then_some(found), out)
}

fn enumeration_not_found(out: *mut This) -> HRESULT {
    if !out.is_null() {
        // SAFETY: the caller supplies a writable output slot when non-null.
        unsafe { out.write(std::ptr::null()) };
    }
    NOT_FOUND
}

/// The DXGI device also answers for the D3D12 device.
extern "system" fn device_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    if crate::device::is_device(iid) {
        return object::answer(DXGI_DEVICE, iid, Some(crate::device::device()), out);
    }
    query(DXGI_DEVICE, iid, &DEVICE_IIDS, this, out)
}
extern "system" fn device_parent(_: This, iid: *const Iid, out: *mut This) -> HRESULT {
    query(DXGI_DEVICE, iid, &ADAPTER_IIDS, &ADAPTER_OBJECT, out)
}
extern "system" fn device_adapter(_: This, out: *mut This) -> HRESULT {
    object::answer(DXGI_DEVICE, &ADAPTER_IIDS[0], Some(&ADAPTER_OBJECT), out)
}

extern "system" fn adapter_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    query(ADAPTER, iid, &ADAPTER_IIDS, this, out)
}
extern "system" fn adapter_parent(_: This, iid: *const Iid, out: *mut This) -> HRESULT {
    query(ADAPTER, iid, &FACTORY_IIDS, &FACTORY_OBJECT, out)
}
extern "system" fn adapter_outputs(_: This, index: u32, out: *mut This) -> HRESULT {
    if index != 0 {
        return enumeration_not_found(out);
    }
    object::answer(ADAPTER, &OUTPUT_IIDS[0], Some(&OUTPUT_OBJECT), out)
}

#[repr(C)]
struct AdapterDescription {
    name: [u16; 128],
    vendor: u32,
    device: u32,
    subsystem: u32,
    revision: u32,
    dedicated_video_memory: usize,
    dedicated_system_memory: usize,
    shared_system_memory: usize,
    luid: [u32; 2],
}
const _: () = assert!(size_of::<AdapterDescription>() == 0x130);

#[repr(C)]
struct AdapterDescription1 {
    base: AdapterDescription,
    flags: u32,
}
const _: () = assert!(size_of::<AdapterDescription1>() == 0x138);

#[repr(C)]
struct AdapterDescription2 {
    base: AdapterDescription,
    flags: u32,
    graphics_preemption: u32,
    compute_preemption: u32,
}
const _: () = assert!(size_of::<AdapterDescription2>() == 0x140);
const _: () = assert!(std::mem::offset_of!(AdapterDescription2, graphics_preemption) == 0x134);

const AMD: u32 = 0x1002;

fn make_adapter_description() -> AdapterDescription {
    let mut name = [0; 128];
    for (slot, unit) in name.iter_mut().zip("VIctory console GPU".encode_utf16()) {
        *slot = unit;
    }
    // shortcut: memory sizes are the title's split (GPU-optimal, standard),
    // not measured; revisit once memory is emulated.
    let (gpu_optimal, standard) = crate::console::current().title_memory();
    AdapterDescription {
        name,
        vendor: AMD,
        device: 0,
        subsystem: 0,
        revision: 0,
        dedicated_video_memory: gpu_optimal,
        dedicated_system_memory: 0,
        shared_system_memory: standard,
        luid: [1, 0],
    }
}

extern "system" fn adapter_description(_: This, out: *mut AdapterDescription) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let description = make_adapter_description();
    // SAFETY: checked non-null; the title passes room for the description.
    unsafe { out.write(description) };
    S_OK
}

extern "system" fn adapter_description1(_: This, out: *mut AdapterDescription1) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let description = AdapterDescription1 {
        base: make_adapter_description(),
        flags: 0,
    };
    // SAFETY: checked non-null; the title passes room for the description.
    unsafe { out.write(description) };
    S_OK
}

extern "system" fn adapter_description2(_: This, out: *mut AdapterDescription2) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let description = AdapterDescription2 {
        base: make_adapter_description(),
        flags: 0,
        graphics_preemption: 0,
        compute_preemption: 0,
    };
    // SAFETY: checked non-null; the title passes room for the description.
    unsafe { out.write(description) };
    S_OK
}

extern "system" fn factory_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    query(FACTORY, iid, &FACTORY_IIDS, this, out)
}
extern "system" fn factory_adapters(_: This, index: u32, out: *mut This) -> HRESULT {
    if index != 0 {
        return enumeration_not_found(out);
    }
    object::answer(FACTORY, &ADAPTER_IIDS[0], Some(&ADAPTER_OBJECT), out)
}

extern "system" fn output_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    query(OUTPUT, iid, &OUTPUT_IIDS, this, out)
}
extern "system" fn output_parent(_: This, iid: *const Iid, out: *mut This) -> HRESULT {
    query(OUTPUT, iid, &ADAPTER_IIDS, &ADAPTER_OBJECT, out)
}

/// IUnknown 3, object 4, device 5 + 2 + 3.
static DEVICE_FUNCTIONS: Table<32> = {
    let mut f = object::missing_table::<DXGI_DEVICE, 32>();
    f[0] = device_query as *const ();
    f[6] = device_parent as *const (); // 0x30
    f[7] = device_adapter as *const (); // 0x38
    Table(f)
};
const _: () = assert!(object::slots(&DEVICE_FUNCTIONS) >= object::console_slots::DXGI_DEVICE);

/// IUnknown 3, object 4, adapter 3 + 1 + 1.
static ADAPTER_FUNCTIONS: Table<24> = {
    let mut f = object::missing_table::<ADAPTER, 24>();
    f[0] = adapter_query as *const ();
    f[6] = adapter_parent as *const (); // 0x30
    f[7] = adapter_outputs as *const (); // 0x38
    f[8] = adapter_description as *const (); // 0x40
    f[10] = adapter_description1 as *const (); // 0x50
    f[11] = adapter_description2 as *const (); // 0x58
    Table(f)
};
const _: () = assert!(object::slots(&ADAPTER_FUNCTIONS) >= object::console_slots::ADAPTER);

/// IUnknown 3, object 4, factory 5 + 2 + 11.
static FACTORY_FUNCTIONS: Table<40> = {
    let mut f = object::missing_table::<FACTORY, 40>();
    f[0] = factory_query as *const ();
    f[7] = factory_adapters as *const (); // 0x38
    f[12] = factory_adapters as *const (); // 0x60, the same for version 1
    Table(f)
};
const _: () = assert!(object::slots(&FACTORY_FUNCTIONS) >= object::console_slots::FACTORY);

/// A display mode as `IDXGIOutput::GetDisplayModeList` lists it (28 bytes).
#[derive(Clone, Copy)]
#[repr(C)]
struct ModeDesc {
    width: u32,
    height: u32,
    refresh: [u32; 2],
    format: u32,
    scanlines: u32,
    scaling: u32,
}
const _: () = assert!(size_of::<ModeDesc>() == 28);

/// A display mode as the console lists it: size, refresh rate (numerator,
/// denominator), format, scanline order, scaling, flags (32 bytes).
#[derive(Clone, Copy)]
#[repr(C)]
struct Mode {
    width: u32,
    height: u32,
    refresh: [u32; 2],
    format: u32,
    scanlines: u32,
    scaling: u32,
    flags: u32,
}
const _: () = assert!(size_of::<Mode>() == 32);

/// Default `DXGI_FORMAT_R8G8B8A8_UNORM` when a caller passes format 0.
const DEFAULT_DISPLAY_FORMAT: u32 = 28;

/// The size of the display the console reports: `VICTORY_DISPLAY_MODE=WxH`
/// if set (as a console reports the television it is plugged into: a
/// Series X on a 1080p set lists a 1080p mode), else 3840x2160.
/// shortcut: not yet the host display's own size by default; make it so
/// once a title is seen to render for the mode it is given.
static OVERRIDE_DISPLAY_MODE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Overrides the display mode reported to the title (e.g. for native ultrawide outputs).
pub fn set_display_mode((w, h): (u32, u32)) {
    OVERRIDE_DISPLAY_MODE.store(
        u64::from(w) | (u64::from(h) << 32),
        std::sync::atomic::Ordering::Release,
    );
}

fn display_size() -> (u32, u32) {
    let ovr = OVERRIDE_DISPLAY_MODE.load(std::sync::atomic::Ordering::Acquire);
    if ovr != 0 {
        return (ovr as u32, (ovr >> 32) as u32);
    }
    static SIZE: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
    *SIZE.get_or_init(|| {
        let asked = std::env::var("VICTORY_DISPLAY_MODE").ok().and_then(|v| {
            let (w, h) = v.trim().split_once(['x', 'X'])?;
            Some((w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?))
        });
        let size = match asked {
            Some((w, h)) if (640..=7680).contains(&w) && (360..=4320).contains(&h) => (w, h),
            _ => (3840, 2160),
        };
        tracing::info!(width = size.0, height = size.1, "display mode reported to the title");
        size
    })
}

/// The refresh rates the mode list offers: 60 Hz, and with
/// `VICTORY_DISPLAY_REFRESH=<hz>` (61..=240, e.g. 120) that rate too, as a
/// console on a television with a faster mode lists it. The title looks for
/// a 120 Hz mode to allow 120 Hz frame intervals.
fn refresh_rates() -> &'static [u32] {
    static RATES: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    RATES.get_or_init(|| {
        let mut rates = vec![60];
        if let Some(hz) = std::env::var("VICTORY_DISPLAY_REFRESH").ok().and_then(|v| v.trim().parse::<u32>().ok()) {
            if (61..=240).contains(&hz) {
                rates.push(hz);
            } else {
                tracing::warn!(hz, "VICTORY_DISPLAY_REFRESH outside 61..=240: ignored");
            }
        }
        tracing::info!(?rates, "display refresh rates reported to the title");
        rates
    })
}

/// The console's mode list: the display size at each rate of
/// [`refresh_rates`] (by default one mode at 60 Hz).
/// shortcut: fixed modes, not the host display's; report the host's rates if
/// a title paces by them.
extern "system" fn display_mode_list(
    _: This,
    format: u32,
    _flags: u32,
    count: *mut u32,
    out: *mut ModeDesc,
) -> HRESULT {
    // SAFETY: the title passes its count (null is tolerated).
    let Some(count) = (unsafe { count.as_mut() }) else {
        return E_INVALIDARG;
    };
    let rates = refresh_rates();
    let n = rates.len() as u32;
    if out.is_null() {
        *count = n;
        return S_OK;
    }
    let fits = (*count).min(n) as usize;
    let (width, height) = display_size();
    let resolved_format = if format == 0 {
        DEFAULT_DISPLAY_FORMAT
    } else {
        format
    };
    for (i, &hz) in rates.iter().take(fits).enumerate() {
        let mode = ModeDesc {
            width,
            height,
            refresh: [hz, 1],
            format: resolved_format,
            scanlines: 1, // progressive
            scaling: 0,
        };
        // SAFETY: checked non-null; `i` < the title's `count`.
        unsafe { out.add(i).write(mode) };
    }
    if *count < n {
        return MORE_DATA;
    }
    *count = n;
    S_OK
}

extern "system" fn modes(
    _: This,
    format: u32,
    _flags: u32,
    count: *mut u32,
    out: *mut Mode,
) -> HRESULT {
    // SAFETY: the title passes its count (null is tolerated).
    let Some(count) = (unsafe { count.as_mut() }) else {
        return E_INVALIDARG;
    };
    let rates = refresh_rates();
    let n = rates.len() as u32;
    if out.is_null() {
        *count = n;
        return S_OK;
    }
    // As DXGI: what fits is written; a short buffer says so and keeps its count.
    let fits = (*count).min(n) as usize;
    let (width, height) = display_size();
    let resolved_format = if format == 0 {
        DEFAULT_DISPLAY_FORMAT
    } else {
        format
    };
    for (i, &hz) in rates.iter().take(fits).enumerate() {
        let mode = Mode {
            width,
            height,
            refresh: [hz, 1],
            format: resolved_format,
            scanlines: 1, // progressive
            scaling: 0,
            flags: 0,
        };
        // SAFETY: checked non-null; `i` < the title's `count`.
        unsafe { out.add(i).write(mode) };
    }
    if *count < n {
        return MORE_DATA;
    }
    *count = n;
    S_OK
}

/// IUnknown 3, object 4, output 15 (12 as on PC, then 3 console ones).
static OUTPUT_FUNCTIONS: Table<32> = {
    let mut f = object::missing_table::<OUTPUT, 32>();
    f[0] = output_query as *const ();
    f[6] = output_parent as *const (); // 0x30
    f[8] = display_mode_list as *const (); // 0x40
    f[21] = modes as *const (); // 0xa8
    Table(f)
};
const _: () = assert!(object::slots(&OUTPUT_FUNCTIONS) >= object::console_slots::OUTPUT);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{E_NOINTERFACE, slot};

    #[test]
    fn the_factory_table_has_room_after_its_last_method() {
        crate::object::assert_room::<{ crate::object::FACTORY }, 40>(&super::FACTORY_FUNCTIONS, 32);
    }

    type Query = extern "system" fn(This, *const Iid, *mut This) -> HRESULT;
    type Get = extern "system" fn(This, *mut This) -> HRESULT;
    type Indexed = extern "system" fn(This, u32, *mut This) -> HRESULT;
    type Describe = extern "system" fn(This, *mut AdapterDescription) -> HRESULT;

    /// Minecraft's startup: device → DXGI device (newest first) → adapter →
    /// description, factory, first output.
    #[test]
    fn startup_walks_from_device_to_output() {
        let d3d = crate::device::device();
        let newest_pc = guid(
            0x6007896c,
            0x3244,
            0x4afd,
            [0xbf, 0x18, 0xa6, 0xd3, 0xbe, 0xda, 0x50, 0x23],
        );
        let mut dxgi = std::ptr::null();
        let qi = slot::<Query>(d3d, 0);
        assert_eq!(qi(d3d, &newest_pc, &mut dxgi), E_NOINTERFACE);
        assert!(dxgi.is_null());
        assert_eq!(qi(d3d, &DEVICE_IIDS[2], &mut dxgi), S_OK);
        assert_eq!(dxgi, device());

        let mut adapter = std::ptr::null();
        assert_eq!(slot::<Get>(dxgi, 0x38)(dxgi, &mut adapter), S_OK);
        let mut description = std::mem::MaybeUninit::<AdapterDescription>::uninit();
        assert_eq!(
            slot::<Describe>(adapter, 0x40)(adapter, description.as_mut_ptr()),
            S_OK
        );
        // SAFETY: written above.
        assert_eq!(unsafe { description.assume_init() }.vendor, AMD);

        let mut factory = std::ptr::null();
        let parent = slot::<Query>(adapter, 0x30);
        assert_eq!(parent(adapter, &FACTORY_IIDS[2], &mut factory), S_OK);
        let mut again = std::ptr::null();
        assert_eq!(slot::<Indexed>(factory, 0x38)(factory, 0, &mut again), S_OK);
        assert_eq!(again, adapter);

        let mut output = std::ptr::null();
        let outputs = slot::<Indexed>(adapter, 0x38);
        assert_eq!(outputs(adapter, 0, &mut output), S_OK);
        assert!(!output.is_null());
        assert_eq!(outputs(adapter, 1, &mut output), NOT_FOUND);
    }

    #[test]
    fn out_of_range_enumeration_clears_output() {
        for (object, offset, method) in [
            (&FACTORY_OBJECT, 0x38, "EnumAdapters"),
            (&FACTORY_OBJECT, 0x60, "EnumAdapters1"),
            (&ADAPTER_OBJECT, 0x38, "EnumOutputs"),
        ] {
            let enumerate = slot::<Indexed>(object, offset);
            let mut out = object as This;
            assert_eq!(enumerate(object, 1, &mut out), NOT_FOUND, "{method}");
            assert!(out.is_null(), "{method} left a stale output pointer");
        }
    }

    #[test]
    fn adapter_desc1_desc2_and_output_display_modes() {
        type Describe1 = extern "system" fn(This, *mut AdapterDescription1) -> HRESULT;
        type Describe2 = extern "system" fn(This, *mut AdapterDescription2) -> HRESULT;
        type GetModes = extern "system" fn(This, u32, u32, *mut u32, *mut ModeDesc) -> HRESULT;
        type GetModesX = extern "system" fn(This, u32, u32, *mut u32, *mut Mode) -> HRESULT;

        let adapter: This = &ADAPTER_OBJECT;
        let mut desc1 = std::mem::MaybeUninit::<AdapterDescription1>::uninit();
        assert_eq!(slot::<Describe1>(adapter, 0x50)(adapter, desc1.as_mut_ptr()), S_OK);
        // SAFETY: written above.
        let desc1 = unsafe { desc1.assume_init() };
        assert_eq!(desc1.base.vendor, AMD);
        assert_eq!(desc1.flags, 0);
        assert_eq!(slot::<Describe1>(adapter, 0x50)(adapter, std::ptr::null_mut()), E_INVALIDARG);

        let mut desc2 = std::mem::MaybeUninit::<AdapterDescription2>::uninit();
        assert_eq!(slot::<Describe2>(adapter, 0x58)(adapter, desc2.as_mut_ptr()), S_OK);
        // SAFETY: written above.
        let desc2 = unsafe { desc2.assume_init() };
        assert_eq!(desc2.base.vendor, AMD);
        assert_eq!((desc2.flags, desc2.graphics_preemption, desc2.compute_preemption), (0, 0, 0));
        assert_eq!(slot::<Describe2>(adapter, 0x58)(adapter, std::ptr::null_mut()), E_INVALIDARG);

        let output: This = &OUTPUT_OBJECT;
        let get_modes = slot::<GetModes>(output, 0x40);
        let mut count = 0u32;
        assert_eq!(get_modes(output, 0, 0, &mut count, std::ptr::null_mut()), S_OK);
        assert!(count >= 1);
        let mut list = vec![
            ModeDesc {
                width: 0,
                height: 0,
                refresh: [0, 0],
                format: 0,
                scanlines: 0,
                scaling: 0,
            };
            count as usize
        ];
        // Format 0 defaults to DXGI_FORMAT_R8G8B8A8_UNORM (28).
        assert_eq!(get_modes(output, 0, 0, &mut count, list.as_mut_ptr()), S_OK);
        assert_eq!(list[0].format, DEFAULT_DISPLAY_FORMAT);
        assert_eq!(list[0].refresh, [60, 1]);
        // Non-zero requested format is echoed back.
        assert_eq!(get_modes(output, 24, 0, &mut count, list.as_mut_ptr()), S_OK);
        assert_eq!(list[0].format, 24);

        // Console 32-byte mode list at 0xa8 also populates non-zero format.
        let get_modes_x = slot::<GetModesX>(output, 0xa8);
        let mut count_x = count;
        let mut list_x = vec![
            Mode {
                width: 0,
                height: 0,
                refresh: [0, 0],
                format: 0,
                scanlines: 0,
                scaling: 0,
                flags: 0,
            };
            count_x as usize
        ];
        assert_eq!(get_modes_x(output, 0, 0, &mut count_x, list_x.as_mut_ptr()), S_OK);
        assert_eq!(list_x[0].format, DEFAULT_DISPLAY_FORMAT);
        assert_eq!(get_modes_x(output, 87, 0, &mut count_x, list_x.as_mut_ptr()), S_OK);
        assert_eq!(list_x[0].format, 87);
    }
}
