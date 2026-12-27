//! What frame generation ([`super::streamline`]) has to know of each of the engine's frames, from its upscaler's call to its present.
//!
//! The call comes on a thread that records, the present on the one that feeds the queues, and the next frame is recorded meanwhile. So copies of
//! depth and motion are made where the upscaler is called ([`copies`]), they wait with the number of the list they are made in ([`recorded`])
//! until that goes to the card ([`went`]), and the present takes them ([`present`]). (As in victory-dilih 1.2.2, whose code much of this is: GPL-3.0.)
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};

use super::streamline;
use crate::d3d::err;

const REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
/// What a picture without the interface is in between its uses.
const BARE_REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
/// Copies taken in turn: Streamline reads a frame's after its present, in work of its own.
const SETS: usize = 4;
/// And so many presents nothing it was given goes.
const KEPT: usize = 8;

fn held<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether there is somebody to give all this to.
pub(super) fn on() -> bool {
    streamline::count() > 0 && streamline::reflex_ready()
}

/// A texture's change of state in the older kind of barrier, which Streamline's own are of as well.
///
/// # Safety
/// An open list; the texture is ours, in `from`, and lives until the list has run.
pub(super) unsafe fn turn(list: &ID3D12GraphicsCommandList7, texture: &ID3D12Resource, from: D3D12_RESOURCE_STATES, to: D3D12_RESOURCE_STATES) {
    let barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer the barrier never releases.
                pResource: unsafe { std::mem::transmute_copy(texture) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: from,
                StateAfter: to,
            }),
        },
    };
    // SAFETY: the caller's.
    unsafe { list.ResourceBarrier(&[barrier]) };
}

fn texture(device: &ID3D12Device, desc: &D3D12_RESOURCE_DESC, state: D3D12_RESOURCE_STATES) -> Result<ID3D12Resource, String> {
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: a plain creation.
    unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, desc, state, None, &mut made) }.map_err(err("a texture for frame generation"))?;
    made.ok_or_else(|| "no texture for frame generation".into())
}

/// Copies of a frame's depth and motion.
pub(super) struct Copies {
    depth: ID3D12Resource,
    motion: ID3D12Resource,
    of: [(u64, u32, i32); 2],
}

struct Sets {
    all: Vec<Arc<Copies>>,
    next: usize,
}
static SETS_MADE: Mutex<Sets> = Mutex::new(Sets { all: Vec::new(), next: 0 });

/// What the upscaler's call says of a frame.
#[derive(Clone, Copy)]
pub(super) struct Said {
    pub(super) render: [u32; 2],
    /// The part of the motion texture that is used.
    pub(super) motion_size: [u32; 2],
    pub(super) motion_scale: [f32; 2],
    pub(super) jitter: [f32; 2],
    pub(super) reset: bool,
    pub(super) planes: [f32; 2],
    pub(super) fov: f32,
    pub(super) depth_inverted: bool,
    pub(super) motion_jittered: bool,
}

/// A frame, from its upscaler's call to its present.
pub(super) struct Inputs {
    copies: Arc<Copies>,
    said: Said,
    camera: Option<Camera>,
}

static PENDING: Mutex<Vec<(u64, Inputs)>> = Mutex::new(Vec::new());
static ANY: AtomicBool = AtomicBool::new(false);
static WENT: Mutex<Option<Inputs>> = Mutex::new(None);
/// Frames with nothing of this at their present; with it but without a camera; lists that never went.
static WITHOUT: AtomicU64 = AtomicU64::new(0);
static NO_CAMERA: AtomicU64 = AtomicU64::new(0);
static LOST: AtomicU64 = AtomicU64::new(0);

/// Records copies of depth and motion.
///
/// # Safety
/// An open list, which both textures are at home for; they live until it has run.
pub(super) unsafe fn copies(list: &ID3D12GraphicsCommandList7, depth: &ID3D12Resource, motion: &ID3D12Resource) -> Result<Arc<Copies>, String> {
    let device = &super::card::get().ok_or("there is no device")?.device;
    // SAFETY: descriptions of live textures.
    let descs = unsafe { [depth.GetDesc(), motion.GetDesc()] };
    let of = descs.each_ref().map(|d| (d.Width, d.Height, d.Format.0));
    let set = {
        let mut sets = held(&SETS_MADE);
        if sets.all.first().is_some_and(|c| c.of != of) {
            // (Who still has one keeps it.)
            (sets.all, sets.next) = (Vec::new(), 0);
        }
        if sets.all.len() < SETS {
            let like = |mut desc: D3D12_RESOURCE_DESC| {
                desc.Alignment = 0;
                desc.Layout = D3D12_TEXTURE_LAYOUT_UNKNOWN;
                desc.Flags &= D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
                desc
            };
            let [d, m] = descs.map(like);
            sets.all.push(Arc::new(Copies { depth: texture(device, &d, REST)?, motion: texture(device, &m, REST)?, of }));
            sets.next = 0;
            sets.all.last().cloned().ok_or("just made")?
        } else {
            let at = sets.next % SETS;
            sets.next = at + 1;
            sets.all[at].clone()
        }
    };
    // SAFETY: the caller's; ours are at rest between lists.
    unsafe {
        for (to, from) in [(&set.depth, depth), (&set.motion, motion)] {
            turn(list, to, REST, D3D12_RESOURCE_STATE_COPY_DEST);
            list.CopyResource(to, from);
            turn(list, to, D3D12_RESOURCE_STATE_COPY_DEST, REST);
        }
    }
    Ok(set)
}

/// They were recorded into the list of this number, on the thread that draws the frame.
pub(super) fn recorded(list: u64, copies: Arc<Copies>, said: Said) {
    let inputs = Inputs { copies, said, camera: camera() };
    let mut pending = held(&PENDING);
    if pending.len() >= 8 {
        pending.remove(0);
        LOST.fetch_add(1, Relaxed);
    }
    pending.push((list, inputs));
    ANY.store(true, Relaxed);
}

/// The list of this number goes to the card, on the thread that presents.
pub(super) fn went(list: u64) {
    if !ANY.load(Relaxed) {
        return;
    }
    let mut pending = held(&PENDING);
    if let Some(i) = pending.iter().position(|(n, _)| *n == list) {
        let (_, mut inputs) = pending.remove(i);
        let mut went = held(&WENT);
        // (A frame that was never shown: that it began anew still counts.)
        inputs.said.reset |= went.as_ref().is_some_and(|before| before.said.reset);
        *went = Some(inputs);
        ANY.store(!pending.is_empty(), Relaxed);
    }
}

/// The frame that is about to be shown.
pub(super) fn take() -> Option<Inputs> {
    held(&WENT).take()
}

/// Pictures without the interface, taken in turn: what is generated is generated from them, and the interface stays as it is.
pub(super) struct Bare {
    of: ([u32; 2], DXGI_FORMAT),
    all: Vec<(ID3D12Resource, D3D12_CPU_DESCRIPTOR_HANDLE)>,
    _views: ID3D12DescriptorHeap,
    next: usize,
}

impl Bare {
    pub(super) fn next(there: &mut Option<Bare>, device: &ID3D12Device, size: [u32; 2], format: DXGI_FORMAT) -> Result<(ID3D12Resource, D3D12_CPU_DESCRIPTOR_HANDLE), String> {
        if there.as_ref().is_none_or(|b| b.of != (size, format)) {
            *there = Some(Bare::new(device, size, format)?);
        }
        let b = there.as_mut().ok_or("just made")?;
        b.next = (b.next + 1) % b.all.len();
        Ok(b.all[b.next].clone())
    }

    fn new(device: &ID3D12Device, size: [u32; 2], format: DXGI_FORMAT) -> Result<Bare, String> {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: size[0].into(),
            Height: size[1],
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        };
        let heap = D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: SETS as u32, ..Default::default() };
        // SAFETY: plain creations; as many views as the heap has room for.
        unsafe {
            let views: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&heap).map_err(err("views for frame generation"))?;
            let first = views.GetCPUDescriptorHandleForHeapStart().ptr;
            let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize;
            let one = |i: usize| {
                let made = texture(device, &desc, BARE_REST)?;
                let at = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: first + step * i };
                device.CreateRenderTargetView(&made, None, at);
                Ok::<_, String>((made, at))
            };
            Ok(Bare { of: (size, format), all: (0..SETS).map(one).collect::<Result<_, _>>()?, _views: views, next: 0 })
        }
    }

    /// # Safety
    /// As [`turn`].
    pub(super) unsafe fn begins(list: &ID3D12GraphicsCommandList7, texture: &ID3D12Resource) {
        // SAFETY: the caller's.
        unsafe { turn(list, texture, BARE_REST, D3D12_RESOURCE_STATE_RENDER_TARGET) };
    }

    /// # Safety
    /// As [`turn`].
    pub(super) unsafe fn ends(list: &ID3D12GraphicsCommandList7, texture: &ID3D12Resource) {
        // SAFETY: the caller's.
        unsafe { turn(list, texture, D3D12_RESOURCE_STATE_RENDER_TARGET, BARE_REST) };
    }
}

type Given = Option<(Arc<Copies>, Option<ID3D12Resource>)>;
static GIVEN: Mutex<VecDeque<Given>> = Mutex::new(VecDeque::new());
static EARLIER: Mutex<Option<View>> = Mutex::new(None);

/// Right before the present of the frame `number`: Streamline is given what there is of it. `bare`: its picture without the interface.
pub(super) fn present(number: u64, inputs: Option<Inputs>, bare: Option<ID3D12Resource>, size: [u32; 2], buffers: u32) {
    if !on() {
        return;
    }
    let mut earlier = held(&EARLIER);
    let view = inputs.as_ref().and_then(|i| View::of(i.camera.as_ref()?, i.said.planes, i.said.fov, i.said.depth_inverted));
    let camera = view.as_ref().map(|view| for_streamline(view, earlier.as_ref().unwrap_or(view)));
    match &inputs {
        None => WITHOUT.fetch_add(1, Relaxed),
        Some(_) => NO_CAMERA.fetch_add(camera.is_none().into(), Relaxed),
    };
    let frame = inputs.as_ref().map(|i| streamline::Frame {
        depth: &i.copies.depth,
        vectors: &i.copies.motion,
        render: i.said.render,
        vectors_size: i.said.motion_size,
        vectors_scale: i.said.motion_scale,
        jitter: i.said.jitter,
        // (Also where there is no frame before that the camera came from.)
        reset: i.said.reset || (camera.is_some() && earlier.is_none()),
        planes: i.said.planes,
        fov: i.said.fov,
        depth_inverted: i.said.depth_inverted,
        vectors_jittered: i.said.motion_jittered,
        camera,
        hudless: bare.as_ref().map(|t| (t, BARE_REST.0 as u32)),
    });
    let generated = streamline::present(number, frame.as_ref(), size, buffers, streamline::count());
    *earlier = if generated { view } else { None };
    let mut given = held(&GIVEN);
    given.push_back(inputs.map(|i| (i.copies, bare)));
    while given.len() > KEPT {
        given.pop_front();
    }
}

/// What the log says of it now and then.
pub(super) fn line() -> Option<String> {
    let said = streamline::line()?;
    let [without, blind, lost] = [&WITHOUT, &NO_CAMERA, &LOST].map(|n| n.load(Relaxed));
    Some(format!("{said}; {without} frames had no depth and motion, {blind} no camera, {lost} lists never went"))
}

/// The engine's camera: its place in the world (rows: right, up, back, position), and how it sees.
#[derive(Clone, Copy, Debug)]
struct Camera {
    matrix: [[f32; 4]; 4],
    near: f32,
    far: f32,
    fov_degrees: f32,
    aspect: f32,
}

/// The one the calling thread draws with: that of the engine's viewport its last pass takes the upscaler's planes from.
fn camera() -> Option<Camera> {
    let base = super::hooks::base()?;
    let v = crate::engine::places().ok()?.viewports?;
    let block = crate::engine::thread_block();
    if block == 0 {
        return None;
    }
    // SAFETY: the thread's own data and the engine's, where the table for this build says they are; the number is held to what there is.
    unsafe {
        let flags = ((block + v.thread_flags) as *const u32).read_unaligned();
        let index = ((base + v.index[usize::from(flags & v.thread_mask != 0)]) as *const i32).read_volatile();
        if !(0..16).contains(&index) {
            return None;
        }
        let record = base + v.table + index as usize * v.record;
        let matrix = ((record + v.camera) as *const [[f32; 4]; 4]).read_volatile();
        let [near, far, fov_degrees, aspect] = ((record + v.perspective) as *const [f32; 4]).read_volatile();
        Some(Camera { matrix, near, far, fov_degrees, aspect })
    }
}

fn for_streamline(view: &View, before: &View) -> streamline::Camera {
    let [right, up, forward, position] = view.axes();
    streamline::Camera {
        view_to_clip: single(&view.to_clip),
        clip_to_view: single(&view.from_clip),
        clip_to_prev_clip: single(&view.clip_to_clip_of(before)),
        prev_clip_to_clip: single(&before.clip_to_clip_of(view)),
        position,
        up,
        right,
        forward,
        near: view.near,
        far: view.far,
        fov: view.fov,
        aspect: view.aspect,
    }
}

type M4 = [[f64; 4]; 4];

fn mul(a: &M4, b: &M4) -> M4 {
    let mut out = [[0.0; 4]; 4];
    for (i, row) in out.iter_mut().enumerate() {
        for (j, v) in row.iter_mut().enumerate() {
            *v = (0..4).map(|k| a[i][k] * b[k][j]).sum();
        }
    }
    out
}

fn single(m: &M4) -> [[f32; 4]; 4] {
    m.map(|row| row.map(|v| v as f32))
}

/// A camera as the feature wants it. Vectors are rows and a matrix stands
/// to their right, as in the title: translation in the fourth row.
#[derive(Clone, Copy)]
struct View {
    /// Camera space to the world, and back.
    to_world: M4,
    from_world: M4,
    /// Camera space to clip space without jitter, and back.
    to_clip: M4,
    from_clip: M4,
    near: f32,
    far: f32,
    /// Radians.
    fov: f32,
    aspect: f32,
}

impl View {
    /// From the title's camera, if it is one: finite, its axes of length
    /// one and at right angles, and its projection the one the dispatch
    /// names.
    fn of(camera: &Camera, planes: [f32; 2], fov_given: f32, depth_inverted: bool) -> Option<View> {
        let m = camera.matrix;
        let axis = |i: usize| [f64::from(m[i][0]), f64::from(m[i][1]), f64::from(m[i][2])];
        let (right, up, back, at) = (axis(0), axis(1), axis(2), axis(3));
        let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let all = [right, up, back, at];
        if !all.iter().flatten().all(|v| v.is_finite()) {
            return None;
        }
        let unit = |a: [f64; 3]| (dot(a, a) - 1.0).abs() < 0.02;
        let square = |a: [f64; 3], b: [f64; 3]| dot(a, b).abs() < 0.02;
        if !(unit(right) && unit(up) && unit(back) && square(right, up) && square(up, back) && square(back, right)) {
            return None;
        }
        // Whichever way round the record has them (the title swaps the
        // dispatch's two when its depth is inverted).
        let (near, far) = (f64::from(camera.near.min(camera.far)), f64::from(camera.near.max(camera.far)));
        let fov = f64::from(camera.fov_degrees).to_radians();
        let aspect = f64::from(camera.aspect);
        if !(near > 0.0 && far > near && far.is_finite() && fov > 0.01 && fov < 3.1 && aspect > 0.1 && aspect < 10.0) {
            return None;
        }
        // The dispatch's planes and field of view come from this record.
        let (least, most) = (f64::from(planes[0].min(planes[1])), f64::from(planes[0].max(planes[1])));
        let close = |a: f64, b: f64| (a - b).abs() <= 1e-3 * a.abs().max(b.abs());
        if !(close(near, least) && close(far, most) && close(fov, f64::from(fov_given))) {
            return None;
        }
        let to_world = [
            [right[0], right[1], right[2], 0.0],
            [up[0], up[1], up[2], 0.0],
            [back[0], back[1], back[2], 0.0],
            [at[0], at[1], at[2], 1.0],
        ];
        // The inverse of a rotation and a translation.
        let from_world = [
            [right[0], up[0], back[0], 0.0],
            [right[1], up[1], back[1], 0.0],
            [right[2], up[2], back[2], 0.0],
            [-dot(at, right), -dot(at, up), -dot(at, back), 1.0],
        ];
        // The camera looks down its negative third axis; depth runs from 0
        // at the near plane to 1 at the far one, or the other way round.
        let (sx, sy) = (1.0 / ((fov / 2.0).tan() * aspect), 1.0 / (fov / 2.0).tan());
        let (a, b) = if depth_inverted {
            (near / (far - near), near * far / (far - near))
        } else {
            (far / (near - far), near * far / (near - far))
        };
        let to_clip = [[sx, 0.0, 0.0, 0.0], [0.0, sy, 0.0, 0.0], [0.0, 0.0, a, -1.0], [0.0, 0.0, b, 0.0]];
        let from_clip = [[1.0 / sx, 0.0, 0.0, 0.0], [0.0, 1.0 / sy, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0 / b], [0.0, 0.0, -1.0, a / b]];
        Some(View { to_world, from_world, to_clip, from_clip, near: near as f32, far: far as f32, fov: fov as f32, aspect: aspect as f32 })
    }

    /// This camera turned where it stands, to look as `from_world` (a world
    /// to view matrix) does; its place in that is not read, so the step

    /// This camera's clip space to `other`'s.
    fn clip_to_clip_of(&self, other: &View) -> M4 {
        mul(&mul(&mul(&self.from_clip, &self.to_world), &other.from_world), &other.to_clip)
    }

    /// The camera in the world: its right, up and forward axes and its
    /// position.
    fn axes(&self) -> [[f32; 3]; 4] {
        let row = |i: usize, sign: f64| [0, 1, 2].map(|j| (self.to_world[i][j] * sign) as f32);
        [row(0, 1.0), row(1, 1.0), row(2, -1.0), row(3, 1.0)]
    }
}

/// A list of ours and its allocator, and our fence's value behind its

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f32) -> Camera {
        let matrix = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [x, 0.0, 0.0, 1.0]];
        Camera { matrix, near: 0.1, far: 1000.0, fov_degrees: 60.0, aspect: 16.0 / 9.0 }
    }

    fn seen(p: [f64; 3], view: &View) -> [f64; 4] {
        let v = mul(&[[p[0], p[1], p[2], 1.0], [0.0; 4], [0.0; 4], [0.0; 4]], &mul(&view.from_world, &view.to_clip))[0];
        [v[0] / v[3], v[1] / v[3], v[2] / v[3], v[3]]
    }

    #[test]
    fn a_point_is_found_where_it_was_the_frame_before() {
        let view = |x| View::of(&at(x), [0.1, 1000.0], 60f32.to_radians(), true).unwrap();
        let (now, before) = (view(1.0), view(0.0));
        let point = [2.0, 1.0, -10.0];
        let [x, y, z, _] = seen(point, &now);
        let there = mul(&[[x, y, z, 1.0], [0.0; 4], [0.0; 4], [0.0; 4]], &now.clip_to_clip_of(&before))[0];
        let was = seen(point, &before);
        assert!((0..3).all(|i| (there[i] / there[3] - was[i]).abs() < 1e-6), "{there:?} {was:?}");
        assert!(was[0] > x, "it was further to the right before the camera went there");
    }

    #[test]
    fn a_camera_of_another_picture_is_none() {
        assert!(View::of(&at(0.0), [0.1, 500.0], 60f32.to_radians(), true).is_none());
        assert!(View::of(&at(0.0), [1000.0, 0.1], 50f32.to_radians(), true).is_none());
    }
}
