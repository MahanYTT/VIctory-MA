//! What the window shows, read back from its buffers, for a window nobody sees.
use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, WINDOW_EX_STYLE, WS_POPUP};
use windows::core::w;

use super::super::testgpu::{Gpu, committed};
use super::*;

/// Keeps what the window shows of every frame.
#[derive(Clone, Default)]
struct Every(Arc<Mutex<Vec<Shot>>>);

impl Shots for Every {
    fn wants(&self, _: u64) -> bool {
        true
    }
    fn take(&self, _: u64, shot: Shot) {
        lock(&self.0).push(shot);
    }
}

struct Never;

impl Shots for Never {
    fn wants(&self, _: u64) -> bool {
        false
    }
    fn take(&self, _: u64, _: Shot) {
        unreachable!()
    }
}

fn hidden([width, height]: [u32; 2]) -> Option<usize> {
    // SAFETY: a plain creation, with a class of the system's.
    unsafe { CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!(""), WS_POPUP, 0, 0, width as i32, height as i32, None, None, None, None) }
        .ok()
        .map(|w| w.0 as usize)
}

/// A texture of the engine's object `object` with these texels of four bytes.
fn texture(gpu: &Gpu, all: &Textures, object: usize, [width, height]: [u32; 2], format: u32, texel: impl Fn(u32, u32) -> u32) -> Arc<Tex> {
    let tex = all.of(object, &[3, 0, 0, 0, width, 0, height, 1 | 1 << 16, format, 1, 0, 0, 5, 0]).unwrap();
    fill(gpu, &tex.resource, [width, height], format, texel);
    tex
}

fn fill(gpu: &Gpu, into: &ID3D12Resource, [width, height]: [u32; 2], format: u32, texel: impl Fn(u32, u32) -> u32) {
    const PITCH: u32 = 256;
    let from = committed(&gpu.device, D3D12_HEAP_TYPE_UPLOAD, u64::from(PITCH * height), D3D12_RESOURCE_FLAG_NONE);
    let place = |r: &ID3D12Resource, kind, what| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer nobody releases.
        pResource: unsafe { std::mem::transmute_copy(r) },
        Type: kind,
        Anonymous: what,
    };
    // SAFETY: rows inside the buffer, a copy of all of them, run before the buffer goes.
    unsafe {
        let mut p = std::ptr::null_mut();
        from.Map(0, None, Some(&mut p)).unwrap();
        for y in 0..height {
            for x in 0..width {
                p.cast::<u8>().add((PITCH * y + 4 * x) as usize).cast::<u32>().write(texel(x, y));
            }
        }
        let rows = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: DXGI_FORMAT(format as i32), Width: width, Height: height, Depth: 1, RowPitch: PITCH },
        };
        let to = place(into, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 });
        let of = place(&from, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: rows });
        gpu.run(|l| l.CopyTextureRegion(&to, 0, 0, 0, &of, None));
    }
}

/// Panels over pictures of 16 x 8, new ones with every fourth picture; none over others. (Pixels are drawn four at a time: the first one's edges go
/// through such fours.)
fn panels(size: [u32; 2]) -> Vec<Arc<Pane>> {
    static ASKED: Mutex<(u32, Vec<Arc<Pane>>)> = Mutex::new((0, Vec::new()));
    if size != [16, 8] {
        return Vec::new();
    }
    let (n, now) = &mut *lock(&ASKED);
    if n.is_multiple_of(4) {
        *now = vec![Arc::new(panel([3, 1], [5, 3], *n)), Arc::new(panel([12, 6], [8, 8], *n))];
    }
    *n += 1;
    // (The first two pictures have none.)
    if *n > 2 { now.clone() } else { Vec::new() }
}

/// A panel whose texels cover nothing, half, all.
fn panel(at: [u32; 2], size: [u32; 2], n: u32) -> Pane {
    let texels = (0..size[0] * size[1]).map(|i| [0, 0x8020_4060, 0xff00_0000 | (n & 63) << 18 | i][i as usize % 3]).collect();
    Pane { at, size, texels }
}

fn plane(object: &usize, colours: u32) -> Plane {
    Plane { token: 0, count: 1, resources: object, part: [0; 2], colours, rest: [0; 7] }
}

fn at(s: &Shot, x: u32, y: u32) -> u32 {
    let i = s.pitch * y as usize + 4 * x as usize;
    u32::from_le_bytes(s.rows[i..i + 4].try_into().unwrap())
}

/// Colours eight bits each, red first.
fn eight(c: u32) -> [i32; 3] {
    [c & 255, c >> 8 & 255, c >> 16 & 255].map(|c| c as i32)
}

fn ten(c: u32) -> [i32; 3] {
    [c & 1023, c >> 10 & 1023, c >> 20 & 1023].map(|c| c as i32)
}

fn near(a: [i32; 3], b: [i32; 3], by: i32) -> bool {
    a.iter().zip(b).all(|(a, b)| (a - b).abs() <= by)
}

#[test]
fn the_window_shows_the_picture_and_the_interface_over_it() {
    let _card_test = crate::d3d::tests::one_at_a_time();
    let Some(gpu) = Gpu::get() else { return };
    let textures = Arc::new(Textures::new(&gpu.device).unwrap());
    let every = Every::default();
    let screen = Screen::new(&gpu.device, gpu.queue.clone(), textures.clone(), Box::new(every.clone()), hidden, panels).unwrap();
    // (The present draws on the queue itself: what fills the textures has to be there first, as the engine's lists are.)
    let (scene, over, large, unknown) = (0x100usize, 0x200usize, 0x300usize, 0x400usize);
    let picture = |x: u32, y: u32| 0xff00_0000 | x * 15 | y * 30 << 8 | (x ^ y) * 9 << 16;
    // Nothing, half of a colour, all of one.
    let interface = |x: u32, _: u32| [0, 0x8000_4020, 0xff30_60c0, 0][x as usize % 4];
    let _held = [
        texture(&gpu, &textures, scene, [16, 8], 28, picture),
        texture(&gpu, &textures, over, [16, 8], 29, interface),
        texture(&gpu, &textures, large, [32, 24], 24, |x, y| 3 << 30 | x * 33 | y * 40 << 10 | 1023 << 20),
    ];
    // SAFETY: pictures of the test's, there for the calls.
    let show = |planes: &[Plane]| unsafe { screen.show(planes.len() as u32, planes.as_ptr()) };
    show(&[plane(&scene, 0), plane(&over, 0)]);
    show(&[plane(&scene, 0)]);
    show(&[plane(&large, 0)]);
    show(&[plane(&unknown, 0)]);
    show(&[]);
    let shots = lock(&every.0);
    let kinds: Vec<_> = shots.iter().map(|s| (s.size, s.format, s.white)).collect();
    let (eights, tens) = (DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM);
    assert_eq!(kinds, [([16, 8], eights, 0.0), ([16, 8], eights, 0.0), ([32, 24], tens, 0.0)], "{}", screen.line());
    for (x, y) in (0..16).flat_map(|x| (0..8).map(move |y| (x, y))) {
        let (under, i) = (eight(picture(x, y)), interface(x, y));
        let left = 1.0 - f64::from(i >> 24) / 255.0;
        let mut want = under;
        want.iter_mut().zip(eight(i)).for_each(|(u, i)| *u = (f64::from(*u) * left).round() as i32 + i);
        assert!(near(eight(at(&shots[0], x, y)), want, 1), "{x} {y}: {:x?} for {want:x?}", at(&shots[0], x, y));
        assert_eq!(at(&shots[1], x, y), picture(x, y), "{x} {y}");
    }
    assert_eq!(ten(at(&shots[2], 31, 23)), [31 * 33, 23 * 40, 1023]);
    // As a picture of eight bits a colour.
    let rows = plain(&shots[2]).unwrap();
    let i = shots[2].pitch * 23 + 4 * 31;
    assert_eq!(rows[i..i + 4], [255, (23.0 * 40.0 / 1023.0 * 255.0f64).round() as u8, 255, 255]);
    drop(shots);
    // Panels of ours lie over both, texel for texel, each picture with its own; what goes beyond the picture is not seen.
    for _ in 0..12 {
        show(&[plane(&scene, 0), plane(&over, 0)]);
    }
    let shots = lock(&every.0);
    for (i, shot) in shots.iter().enumerate().skip(3) {
        // (That many pictures of this size came before: two, and those of this loop.)
        let n = (i as u32 - 1) / 4 * 4;
        for (x, y) in (0..16).flat_map(|x| (0..8).map(move |y| (x, y))) {
            let mut want = eight(at(&shots[0], x, y));
            for (from, size) in [([3, 1], [5, 3]), ([12, 6], [8, 8])] {
                let Some([px, py]) = x.checked_sub(from[0]).zip(y.checked_sub(from[1])).map(|(x, y)| [x, y]).filter(|p| p[0] < size[0] && p[1] < size[1]) else { continue };
                let t = panel(from, size, n).texels[(py * size[0] + px) as usize];
                let left = 1.0 - f64::from(t >> 24) / 255.0;
                let over = [t >> 16 & 255, t >> 8 & 255, t & 255].map(|c| c as i32);
                want.iter_mut().zip(over).for_each(|(w, o)| *w = (f64::from(*w) * left).round() as i32 + o);
            }
            assert!(near(eight(at(shot, x, y)), want, 1), "picture {i}, {x} {y}: {:x} for {want:x?}", at(shot, x, y));
        }
    }
    let sheets = lock(&screen.0).sheets.len();
    assert!(sheets <= 2 * IN_THE_AIR, "{sheets} sheets");
    let line = screen.line();
    assert!(line.contains("15 frames shown, 13 with something laid over") && line.contains("16x8 of format 28"), "{line}");
    assert!(line.contains("nothing was drawn into its picture\": 1"), "{line}");
    let said = gpu.complaints();
    assert!(said.is_empty(), "{}", said.join(" | "));
}

#[test]
fn presents_go_round_with_few_lists_and_let_go_of_what_they_showed() {
    let _card_test = crate::d3d::tests::one_at_a_time();
    let Some(gpu) = Gpu::get() else { return };
    let textures = Arc::new(Textures::new(&gpu.device).unwrap());
    let screen = Screen::new(&gpu.device, gpu.queue.clone(), textures.clone(), Box::new(Never), hidden, |_| Vec::new()).unwrap();
    let (first, second) = (0x100usize, 0x200usize);
    let one = texture(&gpu, &textures, first, [64, 32], 28, |x, y| x * y);
    let two = texture(&gpu, &textures, second, [64, 32], 28, |x, _| x);
    let before = (Arc::strong_count(&one), Arc::strong_count(&two));
    // SAFETY: as above.
    let show = |object: &usize| unsafe { screen.show(1, &raw const *Box::leak(Box::new(plane(object, 0)))) };
    show(&first);
    assert_eq!(Arc::strong_count(&one), before.0 + 1, "the list still reads it, as far as anybody knows");
    for _ in 0..4 * IN_THE_AIR {
        show(&second);
    }
    let s = &mut *lock(&screen.0);
    assert!(s.air.all.len() <= IN_THE_AIR && s.shown == 4 * IN_THE_AIR as u64 + 1, "{} lists, {:?}", s.air.all.len(), s.whys);
    s.air.settle(&s.queue).unwrap();
    assert!(Arc::strong_count(&two) <= before.1 + IN_THE_AIR);
    assert_eq!(Arc::strong_count(&one), before.0, "its list ran, and was used again");
    let said = gpu.complaints();
    assert!(said.is_empty(), "{}", said.join(" | "));
}

/// A present that fails after its list was opened, or as that closes, costs one picture: those after it are shown.
#[test]
fn a_present_that_failed_half_way_is_not_the_last() {
    let _card_test = crate::d3d::tests::one_at_a_time();
    let Some(gpu) = Gpu::get() else { return };
    let textures = Arc::new(Textures::new(&gpu.device).unwrap());
    let screen = Screen::new(&gpu.device, gpu.queue.clone(), textures.clone(), Box::new(Never), hidden, |_| Vec::new()).unwrap();
    let object = 0x100usize;
    let _held = texture(&gpu, &textures, object, [64, 32], 28, |x, y| x * y);
    let present = plane(&object, 0);
    // SAFETY: a picture of the test's, there for the calls.
    let show = || unsafe { screen.show(1, &raw const present) };
    show();
    for n in 0..2 * IN_THE_AIR {
        {
            // What was there when it failed: an open list nobody sent.
            let s = &mut *lock(&screen.0);
            s.air.open(&gpu.device).unwrap_or_else(|why| panic!("after {n}: {why}"));
        }
        show();
    }
    let said = gpu.complaints();
    assert!(said.is_empty(), "{}", said.join(" | "));
    // (Longer than all lists: nobody may wait for a present the card never got.)
    for n in 0..2 * IN_THE_AIR {
        let s = &mut *lock(&screen.0);
        let i = s.air.open(&gpu.device).unwrap_or_else(|why| panic!("after {n}: {why}"));
        // SAFETY: an open list. (It closes only once.)
        unsafe { s.air.all[i].list.Close() }.unwrap();
        assert!(s.air.fly(i, &s.queue).is_err());
    }
    show();
    let s = lock(&screen.0);
    assert_eq!(s.shown, 2 * IN_THE_AIR as u64 + 2, "{:?}", s.whys);
}

/// Buffers that could not be had in another size are asked for again.
#[test]
fn a_window_that_could_not_change_its_size_tries_again() {
    let _card_test = crate::d3d::tests::one_at_a_time();
    let Some(gpu) = Gpu::get() else { return };
    let textures = Arc::new(Textures::new(&gpu.device).unwrap());
    let screen = Screen::new(&gpu.device, gpu.queue.clone(), textures.clone(), Box::new(Never), hidden, |_| Vec::new()).unwrap();
    let (small, large) = (0x100usize, 0x200usize);
    let _held = [texture(&gpu, &textures, small, [16, 8], 28, |x, _| x), texture(&gpu, &textures, large, [32, 24], 28, |x, _| x)];
    // SAFETY: as above.
    let show = |object: &usize| unsafe { screen.show(1, &raw const *Box::leak(Box::new(plane(object, 0)))) };
    show(&small);
    // (DXGI gives no others while somebody has one of these.)
    let kept = lock(&screen.0).chain.as_ref().map(|c| c.targets[0].0.clone());
    show(&large);
    if lock(&screen.0).shown != 1 {
        show(&small);
        assert_eq!(lock(&screen.0).shown, 1);
    }
    drop(kept);
    show(&small);
    show(&large);
    let s = lock(&screen.0);
    let chain = s.chain.as_ref().unwrap();
    assert_eq!((s.shown, chain.size, chain.targets.len()), (if s.whys.is_empty() { 4 } else { 3 }, [32, 24], BUFFERS as usize), "{:?}", s.whys);
}

/// On a screen in HDR: the engine's picture is made for it, the interface is not.
#[test]
fn an_interface_for_an_ordinary_screen_is_brought_to_a_bright_one() {
    let _card_test = crate::d3d::tests::one_at_a_time();
    let Some(gpu) = Gpu::get() else { return };
    const SIZE: [u32; 2] = [16, 4];
    const FORMAT: DXGI_FORMAT = DXGI_FORMAT_R10G10B10A2_UNORM;
    let textures = Textures::new(&gpu.device).unwrap();
    let scene = |x: u32, y: u32| 3 << 30 | x * 60 | y * 200 << 10 | 700 << 20;
    // White, grey, colours; one that covers half of what is under it, one that is not there.
    let colours = [0xffff_ffffu32, 0xff80_8080, 0xff10_90e0, 0xffff_0000, 0x8040_2010, 0];
    let under = texture(&gpu, &textures, 0x100, SIZE, 24, scene);
    let over = texture(&gpu, &textures, 0x200, SIZE, 28, |x, _| *colours.get(x as usize).unwrap_or(&0));
    let mut pass = Pass::new(&gpu.device).unwrap();
    // SAFETY: a target of the test's with its view; lists run before anything goes.
    let mut drawn = |white: f32, under: &Tex, bright: bool, over: Option<&Tex>| unsafe {
        let desc = D3D12_RESOURCE_DESC1 {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: SIZE[0].into(),
            Height: SIZE[1],
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: FORMAT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        };
        let device: ID3D12Device10 = gpu.device.cast().unwrap();
        let mut target: Option<ID3D12Resource> = None;
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        device
            .CreateCommittedResource3(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_BARRIER_LAYOUT_RENDER_TARGET, None, None, None, &mut target)
            .unwrap();
        let target = target.unwrap();
        let views = D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default() };
        let views: ID3D12DescriptorHeap = gpu.device.CreateDescriptorHeap(&views).unwrap();
        let view = views.GetCPUDescriptorHandleForHeapStart();
        gpu.device.CreateRenderTargetView(&target, None, view);
        let mut read = None;
        gpu.run(|l| {
            let part = |t: &'static ID3D12Resource, format: u32, bright| Part { texture: t, format: DXGI_FORMAT(format as i32), bright };
            // (They outlive the call.)
            let lent = |t: &Tex| std::mem::transmute::<&ID3D12Resource, &'static ID3D12Resource>(&t.resource);
            let laid = Laid { under: part(lent(under), under.format, bright), over: over.map(|o| part(lent(o), o.format, false)), white };
            pass.draw(&gpu.device, l, 0, view, SIZE, FORMAT, &laid).unwrap();
            barrier(l, &target, Use::Target, Use::CopiedFrom);
            read = Some(read_back(&gpu.device, l, &target).unwrap());
        });
        let (bytes, rows) = read.unwrap();
        Shot { size: SIZE, format: FORMAT, pitch: rows.RowPitch as usize, rows: mapped(&bytes).unwrap(), white }
    };
    // 100 nits are 0.50808 of the scale, in every colour.
    let shot = drawn(100.0, &under, true, Some(&over));
    assert_eq!(ten(at(&shot, 0, 0)), [520; 3], "white");
    // Seen as an ordinary screen shows it, the interface has its own colours again, and the picture is as it was where nothing covers it.
    let seen = plain(&shot).unwrap();
    for (x, c) in colours.iter().enumerate().take(4) {
        let there = u32::from_le_bytes(seen[4 * x..4 * x + 4].try_into().unwrap());
        assert!(near(eight(there), eight(*c), 2), "{x}: {there:x} for {c:x}");
    }
    for y in 0..4 {
        assert_eq!(at(&shot, 5, y) & 0x3fff_ffff, scene(5, y) & 0x3fff_ffff);
        assert_eq!(at(&shot, 15, y) & 0x3fff_ffff, scene(15, y) & 0x3fff_ffff);
    }
    // Half a colour over half of what is under it: what it would be alone, as much of it as covers.
    let nits = |c: f64| {
        let p = (c / 10000.0).powf(0.1593017578125);
        ((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p)).powf(78.84375)
    };
    let covers = 128.0 / 255.0;
    let l = [0x10, 0x20, 0x40].map(|c| (f64::from(c) / 128.0).powf(2.2));
    let wide = [[0.6274039, 0.3292830, 0.0433131], [0.0690973, 0.9195404, 0.0113623], [0.0163914, 0.0880133, 0.8955953]]
        .map(|m| m.iter().zip(l).map(|(m, l)| m * l).sum::<f64>());
    let under_it = ten(scene(4, 2));
    let want: [i32; 3] =
        std::array::from_fn(|i| (nits(wide[i] * 100.0) * covers * 1023.0 + f64::from(under_it[i]) * (1.0 - covers)).round() as i32);
    assert!(near(ten(at(&shot, 4, 2)), want, 2), "{:?} for {want:?}", ten(at(&shot, 4, 2)));
    // A picture that is not made for such a screen (its menus while it starts) is brought there as well.
    let shot = drawn(100.0, &over, false, None);
    assert_eq!(ten(at(&shot, 0, 0)), [520; 3]);
    // And on an ordinary screen nothing is done to anything.
    let shot = drawn(0.0, &under, false, None);
    assert_eq!(at(&shot, 7, 3), scene(7, 3));
    let said = gpu.complaints();
    assert!(said.is_empty(), "{}", said.join(" | "));
}

#[test]
fn a_picture_that_waits_for_the_screen_never_goes_past_it() {
    let tears = DXGI_PRESENT_ALLOW_TEARING;
    assert_eq!([(0, true), (0, false)].map(|(n, past)| presented(n, past)), [(0, tears), (0, DXGI_PRESENT(0))]);
    // (Windows refuses a present that waits and may tear.)
    assert!((1..=4).all(|n| [true, false].iter().all(|&past| presented(n, past) == (n, DXGI_PRESENT(0)))));
}

#[path = "framegen_tests.rs"]
mod framegen;
