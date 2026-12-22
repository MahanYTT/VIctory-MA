//! Water surface guide for Ray Reconstruction. The title draws water after its
//! G-buffer pass, so without this a water pixel keeps the ground below in the
//! RR guides and retains noisy reflections.
//!
//! Reads the title's water surface and depth right after the water ray prepass
//! dispatch, keeping them in two layer textures tagged with a 2-bit turn so
//! out-of-order lists or frames without water never read stale water guides.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::convert;
use crate::host::HostList;

pub(super) const SURFACE: DXGI_FORMAT = DXGI_FORMAT_R8G8B8A8_UNORM;
pub(super) const DEPTH: DXGI_FORMAT = DXGI_FORMAT_R32_FLOAT;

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

fn water() -> std::sync::MutexGuard<'static, Water> {
    WATER.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn release() {
    let kept = water().kept.take();
    drop(kept);
}

pub(super) fn forget(stale: impl Fn(u64) -> bool) {
    water().turns.left.take_if(|(_, frame)| stale(*frame));
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Bound {
    pub surface: usize,
    pub depth: usize,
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
    if water.kept.as_ref().is_none_or(|kept| kept.size != size) {
        water.kept = None;
        let make = |format| {
            convert::create_texture(&host.device, size, format)
                .map_err(|e| format!("failed creating kept water texture: {e}"))
        };
        water.kept = Some(Kept { size, surface: make(SURFACE)?, depth: make(DEPTH)? });
        tracing::info!(?size, "Ray Reconstruction: water surface guide enabled");
    }
    let Some(kept) = &water.kept else {
        return Err("failed creating kept water texture".to_owned());
    };
    let from = [(&surface.texture, views[0]), (&depth.texture, views[1])];
    convert::record_keep(list, &host.device, made, size, turn, from, [&kept.surface, &kept.depth])?;
    water.turns.left = Some((turn, now));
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
}
