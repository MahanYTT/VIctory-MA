//! The card this renderer draws with (`docs/PC_RENDER.md`, "The card"): which one, what it has to be able to do, its device.
//!
//! A console has one chip, and the game was built for it. A PC has any card or several, so what the game takes for granted is asked here, once and
//! before anything is made: a card that is not enough is named together with all it lacks.
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, PCSTR};

use super::{crash, driver_profile, sampler_places};
use crate::d3d::err;

include!("capabilities.rs");

/// The card's device and the queue for graphics, once [`make`] has made them, and the bytes of memory it has.
pub(super) struct Card {
    pub(super) device: ID3D12Device,
    pub(super) graphics: ID3D12CommandQueue,
    amd: bool,
    pub(super) memory: u64,
    /// (Kept, so that the samplers keep their places.)
    _samplers: Vec<ID3D12RootSignature>,
}

static CARD: OnceLock<Card> = OnceLock::new();

pub(super) fn get() -> Option<&'static Card> {
    CARD.get()
}

/// What this process has of the card's own memory, and how much of it Windows gives it (beyond that, some of it is put away elsewhere).
pub(super) fn memory_used() -> Option<[u64; 2]> {
    memory_of(DXGI_MEMORY_SEGMENT_GROUP_LOCAL)
}

/// Tests: as if Windows gave us no more of the card's memory than so much (`VICTORY_PRETEND_BUDGET_MB`), as on a smaller card.
pub(super) fn pretended(room: u64) -> u64 {
    static MOST: OnceLock<u64> = OnceLock::new();
    room.min(*MOST.get_or_init(|| {
        std::env::var("VICTORY_PRETEND_BUDGET_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).filter(|&mb| mb > 0).map_or(u64::MAX, |mb| mb << 20)
    }))
}

/// So much of what Windows gives us is left free, or the card's memory is short.
const SHORT: u64 = 768 << 20;
static IS_SHORT: AtomicBool = AtomicBool::new(false);

/// A frame ended: whether the card's memory is short is looked at anew.
pub(super) fn look() {
    IS_SHORT.store(memory_used().is_some_and(|[used, room]| used + SHORT > room), Relaxed);
}

/// Whether the card's memory is short: what is only kept for the next one who might want it goes back at once then.
pub(super) fn short() -> bool {
    IS_SHORT.load(Relaxed)
}

/// What is kept for so long with nothing in it is not wanted any more.
const KEPT: Duration = Duration::from_secs(5);

/// Whether memory nothing has been in since then goes back to the card. (By the clock and not by frames alone: those are longest when there is not
/// enough memory.)
pub(super) fn is_done_with(since: Instant) -> bool {
    short() || since.elapsed() >= KEPT
}

/// This memory of the card's is to stay there when there is not enough for everybody. Windows puts away what counts least, and what it put away lies
/// in ordinary memory then, which the card reads fifty times slower, long after there is room again. By itself it holds textures that are drawn to
/// above all the rest; what a frame cannot do without comes to them or above them (`above`), and the textures of the files are the first to go.
pub(super) fn stays(device: &ID3D12Device, heap: &ID3D12Heap, above: bool) {
    let how = if above { D3D12_RESIDENCY_PRIORITY_MAXIMUM } else { D3D12_RESIDENCY_PRIORITY_HIGH };
    // SAFETY: a live heap; both lists live for the call. (If it fails the heap counts as others do.)
    let _ = unsafe { device.cast::<ID3D12Device1>().and_then(|d| d.SetResidencyPriority(1, &heap.cast().ok(), &how)) };
}

/// The bytes in the card's memory, how many there is room for, and how many lie beside it: ordinary memory the card reads, slowly. Some are there on
/// purpose, and what was put away for want of room comes on top.
pub(super) fn memory() -> Option<[u64; 3]> {
    let ([used, room], [beside, _]) = (memory_used()?, memory_of(DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL)?);
    Some([used, room, beside])
}

/// The same in a few words, for the log.
pub(super) fn memory_line([used, room, beside]: [u64; 3]) -> String {
    format!("{} of {} MiB on the card, {} beside it", used >> 20, room >> 20, beside >> 20)
}

/// What this process has of one kind of memory, and what Windows gives it.
fn memory_of(kind: DXGI_MEMORY_SEGMENT_GROUP) -> Option<[u64; 2]> {
    static ADAPTER: OnceLock<Option<IDXGIAdapter3>> = OnceLock::new();
    let device = &get()?.device;
    // SAFETY: plain creations and questions.
    let adapter = ADAPTER.get_or_init(|| unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
        factory.EnumAdapterByLuid(device.GetAdapterLuid()).ok()
    });
    let mut said = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    // SAFETY: as above.
    unsafe { adapter.as_ref()?.QueryVideoMemoryInfo(0, kind, &mut said) }.ok()?;
    let room = if kind == DXGI_MEMORY_SEGMENT_GROUP_LOCAL { pretended(said.Budget) } else { said.Budget };
    Some([said.CurrentUsage, room])
}

/// The cards of this PC, the one Windows (or the player, in its settings) wants for a game first.
fn cards() -> Result<Vec<(IDXGIAdapter1, DXGI_ADAPTER_DESC1)>, String> {
    // SAFETY: plain creations and queries.
    unsafe {
        let factory: IDXGIFactory6 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).map_err(err("the list of graphics cards"))?;
        let all = (0..).map_while(|i| factory.EnumAdapterByGpuPreference::<IDXGIAdapter1>(i, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE).ok());
        Ok(all
            .filter_map(|card| card.GetDesc1().ok().map(|said| (card, said)))
            // (Windows lists a program that draws on the processor among them.)
            .filter(|(_, said)| said.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0)
            .collect())
    }
}

const AMD: u32 = 0x1002;

pub(super) fn is_amd() -> bool {
    get().is_some_and(|card| card.amd)
}

#[cfg(test)]
pub(super) fn test_amd(device: &ID3D12Device) -> bool {
    // SAFETY: test devices are created independently of the global card.
    let id = unsafe { device.GetAdapterLuid() };
    cards().unwrap().iter().any(|(_, desc)| desc.AdapterLuid == id && desc.VendorId == AMD)
}

fn adapter_id(luid: LUID) -> String {
    format!("{:08x}{:08x}", luid.HighPart as u32, luid.LowPart)
}

/// Only the launcher-pinned GPU can be identified before D3D12 capability checks.
fn pinned_amd<T>(cards: Vec<(T, DXGI_ADAPTER_DESC1)>, requested: &str) -> Option<(T, DXGI_ADAPTER_DESC1)> {
    cards.into_iter().find(|(_, desc)| desc.VendorId == AMD && adapter_id(desc.AdapterLuid) == requested)
}

pub(super) fn amd_before_device() -> Option<(Vec<u8>, LUID)> {
    let requested = std::env::var("VICTORY_NATIVE_ADAPTER").ok()?;
    let (card, said) = pinned_amd(cards().ok()?, &requested)?;
    // SAFETY: a DXGI query on the selected adapter. No device has been created.
    let driver = unsafe { card.CheckInterfaceSupport(&IDXGIDevice::IID) }.ok()?;
    let words = [said.VendorId, said.DeviceId, said.SubSysId, said.Revision].map(u32::to_le_bytes).concat();
    Some(([&words[..], &driver.to_le_bytes()].concat(), said.AdapterLuid))
}

/// What is to watch over the device has to be there before it: the debug layer (`VICTORY_D3D12_DEBUG`) and the record of what the card was at when
/// it stopped (`VICTORY_D3D12_DRED`, [`crash`]). Both cost speed.
fn watched() {
    // SAFETY: plain calls, before there is a device.
    unsafe {
        if std::env::var_os("VICTORY_D3D12_DEBUG").is_some() {
            let mut layer: Option<ID3D12Debug> = None;
            match D3D12GetDebugInterface(&mut layer) {
                Ok(()) => layer.iter().for_each(|l| l.EnableDebugLayer()),
                Err(e) => tracing::warn!(error = %e, "PC renderer: there is no debug layer of Direct3D on this PC (VICTORY_D3D12_DEBUG)"),
            }
        }
        if crash::watched() {
            let mut record: Option<ID3D12DeviceRemovedExtendedDataSettings> = None;
            match D3D12GetDebugInterface(&mut record) {
                Ok(()) => record.iter().for_each(|r| {
                    if crash::on() {
                        r.SetAutoBreadcrumbsEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
                    }
                    r.SetPageFaultEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
                }),
                Err(e) => tracing::warn!(error = %e, "PC renderer: there is no record of what the card does (VICTORY_D3D12_DRED)"),
            }
        }
    }
}

/// A message of the debug layer's without its numbers: one says the same of many objects.
fn kind(text: &str) -> String {
    let number = |word: &str| word.starts_with("0x") || word.bytes().all(|c| c.is_ascii_digit());
    text.split(|c: char| !c.is_ascii_alphanumeric()).filter(|word| !number(word)).collect::<Vec<_>>().join(" ")
}

/// What the debug layer says goes into the log: what it says of many objects for the first two of them, and so many different things at the most.
fn hear(device: &ID3D12Device) {
    const TIMES: usize = 2;
    const KINDS: usize = 500;
    unsafe extern "system" fn said(_: D3D12_MESSAGE_CATEGORY, severity: D3D12_MESSAGE_SEVERITY, id: D3D12_MESSAGE_ID, text: PCSTR, _: *mut c_void) {
        static HEARD: Mutex<BTreeMap<(i32, String), usize>> = Mutex::new(BTreeMap::new());
        if severity.0 > D3D12_MESSAGE_SEVERITY_WARNING.0 {
            return;
        }
        // SAFETY: the layer's text, there until this returns.
        let text = unsafe { text.to_string() }.unwrap_or_default();
        let mut heard = HEARD.lock().unwrap_or_else(PoisonError::into_inner);
        let kinds = heard.len();
        let times = heard.entry((id.0, kind(&text))).or_default();
        *times += 1;
        if *times <= TIMES && kinds < KINDS {
            drop(heard);
            // (It also has something to say while a thread goes, which can write no log any more.)
            let _ = std::panic::catch_unwind(|| tracing::warn!("PC renderer: Direct3D's debug layer ({}): {text}", id.0));
        }
    }
    if std::env::var_os("VICTORY_D3D12_DEBUG").is_some()
        && let Ok(messages) = device.cast::<ID3D12InfoQueue1>()
    {
        let mut kept = 0;
        // SAFETY: a function that is always there.
        let heard = unsafe { messages.RegisterMessageCallback(Some(said), D3D12_MESSAGE_CALLBACK_FLAG_NONE, std::ptr::null_mut(), &mut kept) };
        tracing::info!("PC renderer: Direct3D's debug layer watches{}", if heard.is_ok() { "; what it says stands here" } else { "" });
    }
}

/// `D3D12_ERROR_INVALID_REDIST`: the runtime that the program names is not where it says.
const NO_RUNTIME: i32 = 0x887E_0003_u32 as i32;

fn device_of(card: &IDXGIAdapter1) -> Result<ID3D12Device, String> {
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: a plain creation.
    unsafe { D3D12CreateDevice(card, D3D_FEATURE_LEVEL_12_0, &mut device) }.map_err(|e| {
        let why = err("no Direct3D 12 device")(e.clone());
        // (The program names the runtime it wants: `system::program`.)
        if e.code().0 == NO_RUNTIME { format!("{why} (the folder D3D12 with Microsoft's D3D12Core.dll belongs beside the program)") } else { why }
    })?;
    device.ok_or_else(|| "no Direct3D 12 device".into())
}

/// Makes the device of the first card that can do all it takes. An error says what each card lacks. Call once.
pub(super) fn make() -> Result<(), String> {
    watched();
    let mut refused = Vec::new();
    let requested = std::env::var("VICTORY_NATIVE_ADAPTER").ok();
    for (card, said) in cards()? {
        let id = adapter_id(said.AdapterLuid);
        if requested.as_ref().is_some_and(|expected| *expected != id) {
            refused.push(format!("skipping {id}, a different GPU prepared the shaders"));
            continue;
        }
        let name = String::from_utf16_lossy(&said.Description).trim_end_matches('\0').to_owned();
        // This setting persists outside the installation. Never change it
        // during validation or ordinary native play.
        if said.VendorId == driver_profile::NVIDIA
            && std::env::var_os("VICTORY_NATIVE_VALIDATE").is_none()
            && std::env::var("VICTORY_NATIVE_ALLOW_PROFILE").as_deref() == Ok("1")
            && super::only_compiles().is_none()
            && !super::only_collects()
        {
            driver_profile::ask_for_room();
        }
        if said.VendorId == driver_profile::NVIDIA && super::only_compiles().is_none() {
            super::streamline::init(said.AdapterLuid);
        }
        let device = match device_of(&card) {
            Ok(device) => device,
            Err(why) => {
                refused.push(format!("{name}: {why}"));
                continue;
            }
        };
        let can = Can::of(&device);
        let lacks = can.lacks();
        if !lacks.is_empty() {
            refused.push(format!("{name} does not have {}", lacks.join(", ")));
            continue;
        }
        hear(&device);
        // (What the game's heaps are made of is opened from here on, before the game has it.)
        crate::system::pieces::open_with(&device)?;
        // (Before anything else is made with the device.)
        let samplers = sampler_places::take(&device)?;
        // SAFETY: plain creations and queries.
        let (graphics, driver) = unsafe {
            // (Frame generation wants the queue made its way.)
            let graphics: ID3D12CommandQueue = match super::streamline::device_made(&device) {
                Some(queue) => queue,
                None => device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                    .map_err(err("the queue for graphics"))?,
            };
            (graphics, card.CheckInterfaceSupport(&IDXGIDevice::IID).unwrap_or(0) as u64)
        };
        let version: Vec<_> = (0..4).rev().map(|i| (driver >> (16 * i) & 0xffff).to_string()).collect();
        tracing::info!("PC renderer: the card: {name}, {} MiB, driver {}; {can:x?}", said.DedicatedVideoMemory >> 20, version.join("."));
        let _ = CARD.set(Card { device, graphics, amd: said.VendorId == AMD, memory: said.DedicatedVideoMemory as u64, _samplers: samplers });
        return Ok(());
    }
    Err(if refused.is_empty() { "this PC has no graphics card".into() } else { refused.join("; ") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparation_uses_only_the_pinned_amd_adapter() {
        let desc = |vendor, low| DXGI_ADAPTER_DESC1 {
            VendorId: vendor,
            AdapterLuid: LUID { HighPart: -2, LowPart: low },
            ..Default::default()
        };
        let pick = |id| pinned_amd(vec![(1, desc(AMD, 1)), (2, desc(0x10de, 2)), (3, desc(AMD, 3))], id).map(|(n, _)| n);
        assert_eq!(pick("fffffffe00000003"), Some(3));
        assert_eq!(pick("fffffffe00000001"), Some(1));
        for id in ["fffffffe00000002", "fffffffe00000004", "0000000000000003", "3", ""] {
            assert_eq!(pick(id), None);
        }
    }

    #[test]
    fn a_card_that_is_not_enough_is_told_all_it_lacks() {
        assert_eq!(Can::default().lacks().len(), 6);
        let enough = Can { model: 0x66, binding: 3, tiles: 2, mesh: 10, rays: 11, barriers: true };
        assert_eq!(enough.lacks(), Vec::<&str>::new());
        assert_eq!(Can { rays: 10, barriers: false, ..enough }.lacks().iter().map(|l| &l[..6]).collect::<Vec<_>>(), ["ray tr", "enhanc"]);
    }

    #[test]
    fn what_is_said_of_many_objects_is_one_kind() {
        let said = |object, slot| kind(&format!("ID3D12Device::CreateView: Resource (0x{object:016X}:'window {object:#x}') in slot {slot} is no 2D texture"));
        assert_eq!(said(0x255_B8B8_5D10_u64, 7), said(0x9, 341_573));
        assert_ne!(said(9, 7), kind("ID3D12Device::CreateView: Resource (0x9:'window 0x9') in slot 7 is no 3D texture"));
    }

    #[test]
    fn the_card_the_tests_draw_with_is_enough() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        if crate::render::testgpu::Gpu::get().is_none() {
            return;
        }
        let all = cards().unwrap();
        let enough = all.iter().any(|(card, _)| device_of(card).is_ok_and(|device| Can::of(&device).lacks().is_empty()));
        assert!(enough, "{:?}", all.iter().map(|(card, _)| device_of(card).map(|d| Can::of(&d))).collect::<Vec<_>>());
    }
}
