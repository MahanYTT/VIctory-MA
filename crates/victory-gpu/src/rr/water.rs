//! Water and glass surface guides for Ray Reconstruction. The title draws water
//! and reflective glass after its opaque G-buffer pass, so without these layers
//! water and glass pixels keep the ground behind them in the RR guides and
//! retain noisy reflections.
//!
//! Reads the title's water surface + depth (after the water ray prepass
//! dispatch) and glass `R32G32_UINT` surface + optional hit distance, keeping
//! them in layer textures tagged with a 2-bit turn so out-of-order lists or
//! frames without water/glass never read stale guides.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::convert;
use crate::host::HostList;

pub(super) const SURFACE: DXGI_FORMAT = DXGI_FORMAT_R8G8B8A8_UNORM;
pub(super) const DEPTH: DXGI_FORMAT = DXGI_FORMAT_R32_FLOAT;
pub(super) const GLASS_SURFACE: DXGI_FORMAT = DXGI_FORMAT_R32G32_UINT;
pub(super) const GLASS_KEPT: DXGI_FORMAT = DXGI_FORMAT_R32G32B32A32_UINT;

struct Turns {
    view: Option<([u32; 2], u64)>,
    turn: u32,
    left: Option<(u32, u64)>,
    twice: Option<u64>,
}

impl Turns {
    const fn new() -> Turns {
        Turns { view: None, turn: 0, left: None, twice: None }
    }

    fn wanted(&self, size: [u32; 2], now: u64) -> bool {
        self.view.is_some_and(|(view, frame)| view == size && now.saturating_sub(frame) <= super::fresh_frames())
    }

    fn next(&mut self, now: u64) -> Option<u32> {
        if self.left.as_ref().is_some_and(|(_, frame)| *frame == now) {
            self.left = None;
            self.twice = Some(now);
        }
        (self.twice != Some(now)).then(|| {
            self.turn = (self.turn + 1) % convert::TURNS;
            self.turn
        })
    }

    fn take(&mut self, size: [u32; 2], now: u64) -> Option<(u32, u64)> {
        let same = self.view.replace((size, now)).is_some_and(|(view, _)| view == size);
        self.left.take().filter(|_| same)
    }
}

struct Kept {
    size: [u32; 2],
    surface: ID3D12Resource,
    depth: ID3D12Resource,
}

struct Water {
    turns: Turns,
    kept: Option<Kept>,
}
// SAFETY: D3D12 resources are free-threaded; accessed under `WATER`'s mutex.
unsafe impl Send for Water {}
static WATER: Mutex<Water> = Mutex::new(Water { turns: Turns::new(), kept: None });

struct KeptGlass {
    size: [u32; 2],
    guide: ID3D12Resource,
}

struct Glass {
    turns: Turns,
    kept: Option<KeptGlass>,
}
// SAFETY: D3D12 resources are free-threaded; accessed under `GLASS`'s mutex.
unsafe impl Send for Glass {}
static GLASS: Mutex<Glass> = Mutex::new(Glass { turns: Turns::new(), kept: None });

fn water() -> std::sync::MutexGuard<'static, Water> {
    WATER.lock().unwrap_or_else(|e| e.into_inner())
}

fn glass() -> std::sync::MutexGuard<'static, Glass> {
    GLASS.lock().unwrap_or_else(|e| e.into_inner())
}

fn retire_water(old: Kept) {
    crate::host::retire(old.surface);
    crate::host::retire(old.depth);
}

fn retire_glass(old: KeptGlass) {
    crate::host::retire(old.guide);
}

pub(super) fn release() {
    let old_water = water().kept.take();
    let old_glass = glass().kept.take();
    if let Some(old) = old_water {
        retire_water(old);
    }
    if let Some(old) = old_glass {
        retire_glass(old);
    }
}

pub(super) fn forget(stale: impl Fn(u64) -> bool) {
    water().turns.left.take_if(|(_, frame)| stale(*frame));
    glass().turns.left.take_if(|(_, frame)| stale(*frame));
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Bound {
    pub surface: usize,
    pub depth: usize,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct GlassBound {
    pub surface: usize,
    pub hit: Option<usize>,
}

fn plain(desc: &D3D12_RESOURCE_DESC) -> bool {
    desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && desc.DepthOrArraySize == 1
        && desc.SampleDesc.Count == 1
        && !desc.Flags.contains(D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE)
}

pub(super) fn depth_view(desc: &D3D12_RESOURCE_DESC) -> Option<DXGI_FORMAT> {
    let view = match desc.Format {
        DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_R32_FLOAT => DXGI_FORMAT_R32_FLOAT,
        DXGI_FORMAT_R32G8X24_TYPELESS => DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS,
        DXGI_FORMAT_R16_TYPELESS | DXGI_FORMAT_R16_UNORM => DXGI_FORMAT_R16_UNORM,
        _ => return None,
    };
    plain(desc).then_some(view)
}

pub(super) fn glass_view(desc: &D3D12_RESOURCE_DESC) -> Option<DXGI_FORMAT> {
    let view = match desc.Format {
        DXGI_FORMAT_R32G32_TYPELESS | DXGI_FORMAT_R32G32_UINT => GLASS_SURFACE,
        _ => return None,
    };
    plain(desc).then_some(view)
}

pub(super) fn hit_view(desc: &D3D12_RESOURCE_DESC) -> Option<DXGI_FORMAT> {
    let view = match desc.Format {
        DXGI_FORMAT_R16_TYPELESS | DXGI_FORMAT_R16_FLOAT => DXGI_FORMAT_R16_FLOAT,
        DXGI_FORMAT_R16G16_TYPELESS | DXGI_FORMAT_R16G16_FLOAT => DXGI_FORMAT_R16G16_FLOAT,
        DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_R32_FLOAT => DXGI_FORMAT_R32_FLOAT,
        _ => return None,
    };
    plain(desc).then_some(view)
}

fn readable(surface: &D3D12_RESOURCE_DESC, depth: &D3D12_RESOURCE_DESC) -> Option<([u32; 2], [DXGI_FORMAT; 2])> {
    let known = plain(surface) && matches!(surface.Format, DXGI_FORMAT_R8G8B8A8_TYPELESS | DXGI_FORMAT_R8G8B8A8_UNORM);
    let same = (surface.Width, surface.Height) == (depth.Width, depth.Height);
    let size = [u32::try_from(surface.Width).ok()?, surface.Height];
    (known && same).then_some((size, [SURFACE, depth_view(depth)?]))
}

pub(crate) fn keep(list: &HostList, bound: Bound) -> bool {
    match record(list, bound) {
        Ok(recorded) => recorded,
        Err(why) => {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::info!("Ray Reconstruction: water surface omitted from guides: {why} (said once)");
            }
            false
        }
    }
}

fn record(list: &HostList, bound: Bound) -> Result<bool, String> {
    if list.compute {
        return Err("water rays prepared on compute queue".to_owned());
    }
    let Some(host) = crate::host::host() else {
        return Err("host device unavailable".to_owned());
    };
    let copy = |resource: usize| {
        let held = crate::resource::held_texture(resource).ok_or("texture released")?;
        if crate::resource::alias_of(held.get()).is_some() {
            return Err("texture aliases another allocation");
        }
        crate::resource::host_copy_made(held.get()).ok_or("texture has no host copy")
    };
    let (surface, depth) = (copy(bound.surface)?, copy(bound.depth)?);
    // SAFETY: live D3D12 resources.
    let (surface_desc, depth_desc) = unsafe { (surface.texture.GetDesc(), depth.texture.GetDesc()) };
    let (size, views) = readable(&surface_desc, &depth_desc).ok_or_else(|| {
        format!(
            "surface {}x{} fmt {}, depth {}x{} fmt {}",
            surface_desc.Width,
            surface_desc.Height,
            surface_desc.Format.0,
            depth_desc.Width,
            depth_desc.Height,
            depth_desc.Format.0
        )
    })?;
    let now = crate::queue::presented() + 1;
    let mut water = water();
    if !water.turns.wanted(size, now) {
        return Ok(false);
    }
    let made = convert::made_for_map(&host.device)?;
    let Some(turn) = water.turns.next(now) else {
        return Err("two views of the same size had water in one frame".to_owned());
    };
    let mut replaced = None;
    if water.kept.as_ref().is_none_or(|kept| kept.size != size) {
        replaced = water.kept.take();
        let make = |format| {
            convert::create_texture(&host.device, size, format)
                .map_err(|e| format!("failed creating kept water texture: {e}"))
        };
        let made_kept = make(SURFACE).and_then(|surface| make(DEPTH).map(|depth| Kept { size, surface, depth }));
        match made_kept {
            Ok(kept) => {
                water.kept = Some(kept);
                tracing::info!(?size, "Ray Reconstruction: water surface guide enabled");
            }
            Err(why) => {
                drop(water);
                if let Some(old) = replaced {
                    retire_water(old);
                }
                return Err(why);
            }
        }
    }
    let Some(kept) = &water.kept else {
        drop(water);
        if let Some(old) = replaced {
            retire_water(old);
        }
        return Err("failed creating kept water texture".to_owned());
    };
    let from = [(&surface.texture, views[0]), (&depth.texture, views[1])];
    let recorded = convert::record_keep(list, &host.device, made, size, turn, from, [&kept.surface, &kept.depth]);
    if recorded.is_ok() {
        water.turns.left = Some((turn, now));
    }
    drop(water);
    if let Some(old) = replaced {
        retire_water(old);
    }
    recorded?;
    Ok(true)
}

pub(crate) fn keep_glass(list: &HostList, bound: GlassBound) -> bool {
    match record_glass(list, bound) {
        Ok(recorded) => recorded,
        Err(why) => {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::info!("Ray Reconstruction: glass surface omitted from guides: {why} (said once)");
            }
            false
        }
    }
}

fn record_glass(list: &HostList, bound: GlassBound) -> Result<bool, String> {
    if list.compute {
        return Err("glass surface prepared on compute queue".to_owned());
    }
    let Some(host) = crate::host::host() else {
        return Err("host device unavailable".to_owned());
    };
    let copy = |resource: usize| {
        let held = crate::resource::held_texture(resource).ok_or("texture released")?;
        if crate::resource::alias_of(held.get()).is_some() {
            return Err("texture aliases another allocation");
        }
        crate::resource::host_copy_made(held.get()).ok_or("texture has no host copy")
    };
    let surface = copy(bound.surface)?;
    // SAFETY: live D3D12 resource.
    let surface_desc = unsafe { surface.texture.GetDesc() };
    let surface_view = glass_view(&surface_desc).ok_or_else(|| {
        format!(
            "glass surface {}x{} fmt {}",
            surface_desc.Width, surface_desc.Height, surface_desc.Format.0
        )
    })?;
    let size = [
        u32::try_from(surface_desc.Width).map_err(|_| "glass surface width overflows u32".to_owned())?,
        surface_desc.Height,
    ];
    if size[0] == 0 || size[1] == 0 {
        return Err("glass surface has zero extent".to_owned());
    }
    let hit = bound.hit.and_then(|res| {
        let tex = copy(res).ok()?;
        // SAFETY: live D3D12 resource.
        let desc = unsafe { tex.texture.GetDesc() };
        let view = hit_view(&desc).filter(|_| desc.Width > 0 && desc.Height > 0)?;
        Some((tex, view))
    });
    let now = crate::queue::presented() + 1;
    let mut glass = glass();
    if !glass.turns.wanted(size, now) {
        return Ok(false);
    }
    let made = convert::made_for_map(&host.device)?;
    let Some(turn) = glass.turns.next(now) else {
        return Err("two views of the same size had glass in one frame".to_owned());
    };
    let mut replaced = None;
    if glass.kept.as_ref().is_none_or(|kept| kept.size != size) {
        replaced = glass.kept.take();
        match convert::create_texture(&host.device, size, GLASS_KEPT) {
            Ok(guide) => {
                glass.kept = Some(KeptGlass { size, guide });
                tracing::info!(?size, "Ray Reconstruction: glass surface guide enabled");
            }
            Err(e) => {
                drop(glass);
                if let Some(old) = replaced {
                    retire_glass(old);
                }
                return Err(format!("failed creating kept glass texture: {e}"));
            }
        }
    }
    let Some(kept) = &glass.kept else {
        drop(glass);
        if let Some(old) = replaced {
            retire_glass(old);
        }
        return Err("failed creating kept glass texture".to_owned());
    };
    let hit_ref = hit.as_ref().map(|(tex, view)| (&tex.texture, *view));
    let recorded = convert::record_keep_glass(
        list,
        &host.device,
        made,
        size,
        turn,
        (&surface.texture, surface_view),
        hit_ref,
        &kept.guide,
    );
    if recorded.is_ok() {
        glass.turns.left = Some((turn, now));
    }
    drop(glass);
    if let Some(old) = replaced {
        retire_glass(old);
    }
    recorded?;
    Ok(true)
}

pub(super) struct Taken {
    pub surface: ID3D12Resource,
    pub depth: ID3D12Resource,
    pub turn: u32,
    pub frame: u64,
}

pub(super) fn take(size: [u32; 2]) -> Option<Taken> {
    let mut water = water();
    let (turn, frame) = water.turns.take(size, crate::queue::presented() + 1)?;
    let kept = water.kept.as_ref().filter(|kept| kept.size == size)?;
    Some(Taken { surface: kept.surface.clone(), depth: kept.depth.clone(), turn, frame })
}

pub(super) struct TakenGlass {
    pub guide: ID3D12Resource,
    pub turn: u32,
    pub frame: u64,
}

pub(super) fn take_glass(size: [u32; 2]) -> Option<TakenGlass> {
    let mut glass = glass();
    let (turn, frame) = glass.turns.take(size, crate::queue::presented() + 1)?;
    let kept = glass.kept.as_ref().filter(|kept| kept.size == size)?;
    Some(TakenGlass { guide: kept.guide.clone(), turn, frame })
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIEW: [u32; 2] = [1712, 960];

    fn prepass(turns: &mut Turns, now: u64) -> Option<u32> {
        let turn = turns.wanted(VIEW, now).then(|| turns.next(now)).flatten()?;
        turns.left = Some((turn, now));
        Some(turn)
    }

    #[test]
    fn each_conversion_takes_the_water_of_its_own_frame_once() {
        let mut turns = Turns::new();
        assert_eq!(prepass(&mut turns, 1), None);
        assert_eq!(turns.take(VIEW, 1), None);
        assert!(turns.wanted(VIEW, 2) && !turns.wanted([856, 480], 2) && !turns.wanted(VIEW, 60));
        let mut last = 0;
        for now in 2..12 {
            let turn = prepass(&mut turns, now).unwrap();
            assert_ne!(turn, last);
            last = turn;
            assert_eq!(turns.take(VIEW, now + now % 2), Some((turn, now)));
            assert_eq!(turns.take(VIEW, now + 1), None);
        }
    }

    fn desc_2d(format: DXGI_FORMAT, samples: u32, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 1920,
            Height: 1080,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: samples, Quality: 0 },
            Flags: flags,
            ..Default::default()
        }
    }

    #[test]
    fn glass_view_and_hit_view_enforce_single_sample_2d_and_formats() {
        assert_eq!(glass_view(&desc_2d(DXGI_FORMAT_R32G32_UINT, 1, D3D12_RESOURCE_FLAG_NONE)), Some(GLASS_SURFACE));
        assert_eq!(glass_view(&desc_2d(DXGI_FORMAT_R32G32_TYPELESS, 1, D3D12_RESOURCE_FLAG_NONE)), Some(GLASS_SURFACE));
        assert_eq!(glass_view(&desc_2d(DXGI_FORMAT_R32G32_UINT, 4, D3D12_RESOURCE_FLAG_NONE)), None);
        assert_eq!(glass_view(&desc_2d(DXGI_FORMAT_R32G32_UINT, 1, D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE)), None);
        assert_eq!(glass_view(&desc_2d(DXGI_FORMAT_R8G8B8A8_UNORM, 1, D3D12_RESOURCE_FLAG_NONE)), None);

        assert_eq!(hit_view(&desc_2d(DXGI_FORMAT_R16_FLOAT, 1, D3D12_RESOURCE_FLAG_NONE)), Some(DXGI_FORMAT_R16_FLOAT));
        assert_eq!(hit_view(&desc_2d(DXGI_FORMAT_R16_TYPELESS, 1, D3D12_RESOURCE_FLAG_NONE)), Some(DXGI_FORMAT_R16_FLOAT));
        assert_eq!(hit_view(&desc_2d(DXGI_FORMAT_R16G16_FLOAT, 1, D3D12_RESOURCE_FLAG_NONE)), Some(DXGI_FORMAT_R16G16_FLOAT));
        assert_eq!(hit_view(&desc_2d(DXGI_FORMAT_R32_TYPELESS, 1, D3D12_RESOURCE_FLAG_NONE)), Some(DXGI_FORMAT_R32_FLOAT));
        assert_eq!(hit_view(&desc_2d(DXGI_FORMAT_R8_UNORM, 1, D3D12_RESOURCE_FLAG_NONE)), None);
    }

    #[test]
    fn duplicate_unconsumed_glass_snapshot_in_one_frame_is_suppressed() {
        let mut turns = Turns::new();
        assert_eq!(turns.take(VIEW, 5), None);
        let first = prepass(&mut turns, 5).expect("first glass snapshot in frame 5");
        assert_eq!(prepass(&mut turns, 5), None, "second unconsumed snapshot in frame 5 must be rejected");
        assert_eq!(turns.take(VIEW, 5), None);
        let next = prepass(&mut turns, 6).expect("frame 6 recovers cleanly");
        assert_ne!(next, first);
    }
}
