//! Painted performance telemetry recorder: the frame thread records frame
//! intervals ([`frame`]); a dedicated worker thread paints the active VIctory-MA
//! card (`Size::Small` compact card or `Size::Medium` studio telemetry panel)
//! every 500 ms and submits straight-alpha RGBA images to the overlay blender.

mod canvas;
mod paint;
mod small;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use canvas::{Align, Canvas, Face};
use paint::{O_GREEN, O_GREEN_BG, Snapshot, blend_rgb};

/// How often the panel is painted anew.
const EVERY: Duration = Duration::from_millis(500);
/// What the 1% low is computed over.
const MINUTE_MS: f64 = 60_000.0;
/// Warmup period after opening before frames count toward 1% low.
const WARM_MS: f64 = 2000.0;
/// Minimum interval before computing FPS.
const MIN_RATE_MS: f64 = 100.0;
/// Rolling sparkline history capacity (190 × 0.5 s = 95 s / ~2 min).
const HISTORY: usize = 190;

/// The output's size the panel was last asked for, as `width << 32 | height` (0: not yet).
static OUTPUT: AtomicU64 = AtomicU64::new(0);

struct Recorder {
    start: Instant,
    minute: VecDeque<(f64, f32)>,
    counts: (u64, f64, u32),
    last_paint: f64,
    last_frame: Option<Instant>,
    history: [VecDeque<f32>; 4],
    prev_cpu: Option<((u64, u64, u64), Instant)>,
    cores: f64,
    fsr_ver: Option<String>,
    last_snapshot: Option<Snapshot>,
    to_paint: Sender<Snapshot>,
}

static RECORDER: Mutex<Option<Recorder>> = Mutex::new(None);

fn panel_active(size: super::perf::Size) -> bool {
    matches!(size, super::perf::Size::Small | super::perf::Size::Medium)
}

/// One of the title's frames reached the host's present while the panel is visible.
pub(super) fn frame(presents: u64) {
    let mut held = RECORDER.lock().unwrap_or_else(|e| e.into_inner());
    let size = super::perf::size();
    if !panel_active(size) {
        return;
    }
    let r = held.get_or_insert_with(|| Recorder {
        start: Instant::now(),
        minute: VecDeque::new(),
        counts: (presents, 0.0, 0),
        last_paint: -1e9,
        last_frame: None,
        history: std::array::from_fn(|_| VecDeque::with_capacity(HISTORY + 1)),
        prev_cpu: Some((cpu_times(), Instant::now())),
        cores: std::thread::available_parallelism().map_or(1, |n| n.get()) as f64,
        fsr_ver: None,
        last_snapshot: None,
        to_paint: painter(),
    });
    let at = Instant::now();
    let now = at.duration_since(r.start).as_secs_f64() * 1000.0;
    let ms = r
        .last_frame
        .replace(at)
        .map_or(0.0, |last| at.duration_since(last).as_secs_f32() * 1000.0);
    r.counts.2 += 1;
    if ms > 0.0 && now >= WARM_MS {
        r.minute.push_back((now, ms));
        while r.minute.front().is_some_and(|f| now - f.0 > MINUTE_MS) {
            r.minute.pop_front();
        }
    }
    if now - r.last_paint < EVERY.as_secs_f64() * 1000.0 || now - r.counts.1 < MIN_RATE_MS {
        return;
    }
    r.last_paint = now;
    let snapshot = r.snapshot(now, presents, size == super::perf::Size::Medium);
    let _ = r.to_paint.send(snapshot);
}

/// F3 / F9 or the menu changed the panel's size to `size`.
pub(super) fn sized(size: super::perf::Size) {
    let mut held = RECORDER.lock().unwrap_or_else(|e| e.into_inner());
    if !panel_active(size) {
        *held = None;
        super::hide_corner();
        return;
    }
    if let Some(r) = held.as_mut()
        && let Some(mut snapshot) = r.last_snapshot.clone()
    {
        snapshot.mode_medium = size == super::perf::Size::Medium;
        snapshot.height = output().1;
        r.last_snapshot = Some(snapshot.clone());
        let _ = r.to_paint.send(snapshot);
    }
}

/// Repaints the panel immediately from its most recent figures when a `panel_*`
/// option changes live in the F10/F1 menu.
pub(crate) fn repaint_now() {
    let size = super::perf::size();
    if !panel_active(size) {
        return;
    }
    let mut held = RECORDER.lock().unwrap_or_else(|e| e.into_inner());
    let size = super::perf::size();
    if !panel_active(size) {
        return;
    }
    if let Some(r) = held.as_mut()
        && let Some(mut snapshot) = r.last_snapshot.clone()
    {
        snapshot.mode_medium = size == super::perf::Size::Medium;
        snapshot.height = output().1;
        r.last_snapshot = Some(snapshot.clone());
        let _ = r.to_paint.send(snapshot);
    }
}

fn quality_name(scale: f32, native_word: &str) -> String {
    if scale >= 0.99 {
        native_word.to_owned()
    } else if scale >= 0.75 {
        "ULTRA Q".to_owned()
    } else if scale >= 0.65 {
        "QUALITY".to_owned()
    } else if scale >= 0.56 {
        "BALANCED".to_owned()
    } else if scale >= 0.48 {
        "PERF".to_owned()
    } else if scale >= 0.30 {
        "ULTRA PERF".to_owned()
    } else {
        format!("{:.0}%", (scale * 100.0).clamp(1.0, 99.0))
    }
}

fn framegen_summary(
    screen_fps: f64,
    generator: Option<crate::dlssfg::Generator>,
    gen_each: u32,
) -> (&'static str, String, bool) {
    match generator {
        Some(g) => {
            let n = gen_each + 1;
            let lbl = match g {
                crate::dlssfg::Generator::Dlss => match n {
                    2 => "FG 2X",
                    3 => "FG 3X",
                    4 => "FG 4X",
                    5 => "FG 5X",
                    6 => "FG 6X",
                    _ => "FG",
                },
                crate::dlssfg::Generator::Fsr => "FSR 2X",
            };
            (lbl, format!("{screen_fps:.1} FPS"), true)
        }
        None => ("FG", "OFF".to_owned(), false),
    }
}

fn upscaler_summary(height: u32, cached_fsr: &mut Option<String>) -> (&'static str, String) {
    let up = crate::dlss::upscaler();
    let scale = crate::dlss::current_scale();
    match up {
        crate::dlss::DLSS => {
            let q = quality_name(scale, "DLAA");
            let val = match crate::dlss::current_preset_label() {
                Some(p) => format!("{q} ({p})"),
                None => q,
            };
            ("DLSS", val)
        }
        crate::dlss::FSR => {
            if cached_fsr.is_none() {
                *cached_fsr = crate::fsr::version();
            }
            let lbl = match cached_fsr.as_deref() {
                Some(v) if v.starts_with("4.") => "FSR 4",
                Some(v) if v.starts_with("3.") => "FSR 3",
                _ => "FSR",
            };
            ("UPSCALER", format!("{lbl} {}", quality_name(scale, "NATIVE")))
        }
        crate::dlss::XESS => ("XESS", quality_name(scale, "NATIVE")),
        _ => ("UPSCALER", format!("NATIVE {height}P")),
    }
}

fn latency_summary_from(
    framewarp: bool,
    reflex: Option<crate::reflex::Mode>,
    pacer: bool,
) -> (String, bool) {
    if framewarp {
        return ("REFLEX 2 WARP".to_owned(), true);
    }
    match reflex {
        Some(crate::reflex::Mode::Boost) => ("REFLEX ON + BOOST".to_owned(), true),
        Some(crate::reflex::Mode::On | crate::reflex::Mode::Off) => ("REFLEX ON".to_owned(), true),
        None if pacer => ("GPU PACER".to_owned(), true),
        None => ("OFF".to_owned(), false),
    }
}

fn latency_summary() -> (String, bool) {
    latency_summary_from(
        crate::framewarp::active(),
        crate::reflex::active_mode(),
        crate::pacer::is_active(),
    )
}

/// Paints a compact `"RCache"` pill into the Medium telemetry header immediately
/// left of the `"F3"` keycap badge when the world-space GPU radiance cache is
/// actively serving hits, keeping the panel dimensions and border chrome intact.
fn paint_rcache_pill(c: &mut Canvas) {
    let k = c.k;
    if c.w == 0 || c.h == 0 || !k.is_finite() || k <= 0.0 {
        return;
    }
    let px = |v: f32| (v * k).round() as u32;
    let border = k.round().max(1.0) as u32;
    let bar_h = px(3.0).max(2);
    let hdr_h = px(22.0).max(16);
    let pad_x = 10.0 * k;
    let right_x = c.w.saturating_sub(px(10.0));
    let f3_w = px(24.0).max(16);
    let badge_h = px(13.0).max(10);
    let by0 = bar_h + hdr_h.saturating_sub(badge_h) / 2;
    let gap = px(4.0).max(3);

    let (title_w, _) = c.measure_face(Face::Ui, 10.5 * k, 700, "VICTORY-MA TELEMETRY");
    let title_end = (pad_x + title_w).ceil() as u32 + gap;

    let f_pill = 8.5 * k;
    let (tw, th) = c.measure_face(Face::Ui, f_pill, 700, "RCache");
    let pad_pill = px(4.0).max(3);
    let pill_w = tw.ceil() as u32 + pad_pill * 2;
    let bx1 = right_x.saturating_sub(f3_w + gap);
    let bx0 = bx1.saturating_sub(pill_w);
    if bx0 < title_end || bx1 <= bx0 || by0 + badge_h > (bar_h + hdr_h).min(c.h) {
        return;
    }

    let rim = blend_rgb(O_GREEN_BG, O_GREEN, 60, 100);
    c.fill_pill(bx0, by0, bx1, by0 + badge_h, border, O_GREEN_BG, rim, 1.0);
    c.text_face(
        Face::Ui,
        (bx0 + bx1) as f32 * 0.5,
        by0 as f32 + (badge_h as f32 - th) * 0.5,
        f_pill,
        700,
        O_GREEN,
        1.0,
        Align::Center,
        false,
        "RCache",
    );
}

#[cfg(windows)]
fn pc_memory() -> (u64, u64) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain zero-initialized Win32 struct with `dwLength` set before call.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: valid initialized `MEMORYSTATUSEX` out-parameter.
    unsafe { GlobalMemoryStatusEx(&mut m) };
    (m.ullAvailPhys, m.ullTotalPhys)
}

#[cfg(not(windows))]
fn pc_memory() -> (u64, u64) {
    (0, 0)
}

#[cfg(windows)]
fn cpu_times() -> (u64, u64, u64) {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes, GetSystemTimes};
    let t = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    let z = || FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut exited, mut kernel, mut user) = (z(), z(), z(), z());
    // SAFETY: current process pseudo-handle and stack `FILETIME` out-pointers.
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) };
    let (mut idle, mut sys_kernel, mut sys_user) = (z(), z(), z());
    // SAFETY: three valid stack `FILETIME` out-pointers.
    unsafe { GetSystemTimes(&mut idle, &mut sys_kernel, &mut sys_user) };
    (t(kernel) + t(user), t(idle), t(sys_kernel) + t(sys_user))
}

#[cfg(not(windows))]
fn cpu_times() -> (u64, u64, u64) {
    (0, 0, 0)
}

fn cpu_percent(before: (u64, u64, u64), now: (u64, u64, u64), seconds: f64, cores: f64) -> (f64, f64) {
    let ours = now.0.saturating_sub(before.0) as f64 / 1e7;
    let game = 100.0 * ours / (seconds * cores).max(1e-9);
    let idle = now.1.saturating_sub(before.1) as f64;
    let all = now.2.saturating_sub(before.2) as f64;
    let pc = if all > 0.0 { 100.0 * (all - idle) / all } else { 0.0 };
    (game.clamp(0.0, 100.0), pc.clamp(0.0, 100.0))
}

impl Recorder {
    fn snapshot(&mut self, now: f64, presents: u64, mode_medium: bool) -> Snapshot {
        let (presents0, at0, frames) = self.counts;
        let secs = ((now - at0) / 1000.0).max(0.001);
        let title = f64::from(frames) / secs;
        let screen = (presents - presents0) as f64 / secs;
        self.counts = (presents, now, 0);

        let lows = super::perf::frame_lows(self.minute.iter().map(|f| f.1));
        let worst_ms = lows.map_or_else(
            || f64::from(self.minute.iter().map(|f| f.1).fold(0.0f32, f32::max)),
            |[_, _, w]| f64::from(w),
        );
        let generator = crate::dlssfg::running();
        let gen_each = if generator.is_some() { crate::dlssfg::generated_each() } else { 0 };
        let fg_mult = if generator.is_some() { gen_each + 1 } else { 0 };
        // `PRESENTS` tracks both NGX and Streamline actually presented generated frames.
        let screen_fps = if fg_mult > 1 { screen } else { title };
        let (fg_label, fg_value, fg_active) =
            framegen_summary(screen_fps, generator, gen_each);

        let (width_out, height) = output();
        let _ = width_out;
        let (upscaler_label, upscaler_value) = upscaler_summary(height, &mut self.fsr_ver);
        let (latency_value, latency_active) = latency_summary();
        let rt_active = crate::rt::active();
        let (gpu_busy_pct, draws, dropped, prepare_ms, copy_back_ms) = super::perf::latest_second();

        let gb = |bytes: u64| bytes as f64 / f64::from(1u32 << 30);
        let private = crate::host::private_bytes();
        let (free_ram, total_ram) = pc_memory();
        let (vram_budget, vram_used, shared_bytes) = crate::host::host()
            .and_then(|h| h.video_memory_groups())
            .map_or((0, 0, 0), |[own, shared]| (own[0], own[1], shared[1]));

        let cpu_now = (cpu_times(), Instant::now());
        let (cpu_game_pct, cpu_pc_pct) = match self.prev_cpu.replace(cpu_now) {
            Some((before, at)) => cpu_percent(before, cpu_now.0, (cpu_now.1 - at).as_secs_f64(), self.cores),
            None => (0.0, 0.0),
        };

        let ratio = |a: u64, b: u64| if b == 0 { 0.0 } else { (a as f32 / b as f32).clamp(0.0, 1.0) };
        let fps_ceil = crate::frame::target_fps()
            .unwrap_or_else(|| if screen_fps > 120.0 { 240.0 } else if screen_fps > 60.0 { 120.0 } else { 60.0 })
            .max(screen_fps)
            .max(60.0);
        let samples = [
            ((screen_fps / fps_ceil) as f32).clamp(0.0, 1.0),
            ((cpu_game_pct / 100.0) as f32).clamp(0.0, 1.0),
            ratio(private, total_ram),
            ratio(vram_used, vram_budget),
        ];
        for (ring, val) in self.history.iter_mut().zip(samples) {
            if ring.len() >= HISTORY {
                ring.pop_front();
            }
            ring.push_back(val);
        }

        let snap = Snapshot {
            mode_medium,
            fps: title,
            screen_fps,
            frame_ms: if title > 0.0 { 1000.0 / title } else { 0.0 },
            low1_fps: lows.map_or(0.0, |[ms, _, _]| 1000.0 / f64::from(ms)),
            worst_ms,
            trend: 0.0,
            counted: lows.is_some(),
            fg_label,
            fg_value,
            fg_active,
            upscaler_label,
            upscaler_value,
            latency_value,
            latency_active,
            rt_active,
            draws,
            dropped,
            prepare_ms,
            gpu_busy_pct,
            copy_back_ms,
            ram_gb: gb(private),
            free_ram_gb: gb(free_ram),
            total_ram_gb: gb(total_ram),
            vram_used_gb: gb(vram_used),
            vram_budget_gb: gb(vram_budget),
            shared_gb: gb(shared_bytes),
            cpu_game_pct,
            cpu_pc_pct,
            history: self.history.each_ref().map(|q| q.iter().copied().collect()),
            height,
        };
        self.last_snapshot = Some(snap.clone());
        snap
    }
}

fn output() -> (u32, u32) {
    match OUTPUT.load(Ordering::Relaxed) {
        0 => (1920, 1080),
        v => ((v >> 32) as u32, v as u32),
    }
}

type Strip = Arc<(u32, u32, Vec<[u8; 4]>)>;

fn painter() -> Sender<Snapshot> {
    let (to, from) = std::sync::mpsc::channel::<Snapshot>();
    let _ = std::thread::Builder::new()
        .name("victory-perf-panel".into())
        .spawn(move || paint_loop(from));
    to
}

/// Smoothly interpolates displayed FPS numbers, sparkline head, and trend color
/// between 500 ms samples (~24 Hz while animating, sleeps idle when settled).
fn paint_loop(from: Receiver<Snapshot>) {
    const ANIM_STEP: Duration = Duration::from_millis(42);
    let mut target: Option<Snapshot> = None;
    let mut disp_fps = 0.0_f64;
    let mut disp_screen_fps = 0.0_f64;
    let mut disp_frame_ms = 0.0_f64;
    let mut disp_low1_fps = 0.0_f64;
    let mut disp_trend = 0.0_f32;
    let mut disp_tail = 0.0_f32;
    let mut last_tick = Instant::now();
    let mut initialized = false;

    loop {
        let was_idle = target.is_none();
        let next = if !was_idle {
            match from.recv_timeout(ANIM_STEP) {
                Ok(s) => Some(s),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match from.recv() {
                Ok(s) => Some(s),
                Err(_) => break,
            }
        };

        if let Some(mut newest) = next {
            while let Ok(newer) = from.try_recv() {
                newest = newer;
            }
            if initialized {
                let prev_hero = if newest.fg_active { disp_screen_fps } else { disp_fps };
                let new_hero = if newest.fg_active { newest.screen_fps } else { newest.fps };
                let delta = (new_hero - prev_hero) as f32;
                if delta.abs() > 0.8 {
                    // Noticeable green rise or coral dip flash that decays smoothly back to green.
                    disp_trend = (delta / 8.0).clamp(-1.0, 1.0);
                }
                if was_idle {
                    // Take one clean animation step on wake instead of jumping after sleeping.
                    last_tick = Instant::now() - ANIM_STEP;
                }
            } else {
                disp_fps = newest.fps;
                disp_screen_fps = newest.screen_fps;
                disp_frame_ms = newest.frame_ms;
                disp_low1_fps = newest.low1_fps;
                disp_tail = newest.history[0].last().copied().unwrap_or(0.0);
                initialized = true;
            }
            target = Some(newest);
        }

        if RECORDER.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            initialized = false;
            target = None;
            continue;
        }

        let Some(ref tgt) = target else {
            continue;
        };

        let now = Instant::now();
        let dt = now.saturating_duration_since(last_tick).as_secs_f32().clamp(0.005, 0.08);
        last_tick = now;

        // Exponential damping: crisp ~180 ms glide for FPS counters, softer ~650 ms decay for trend color.
        let alpha_num = f64::from(1.0 - (-10.0 * dt).exp());
        let alpha_tail = 1.0 - (-10.0 * dt).exp();
        let alpha_trend = 1.0 - (-3.2 * dt).exp();

        disp_fps += (tgt.fps - disp_fps) * alpha_num;
        disp_screen_fps += (tgt.screen_fps - disp_screen_fps) * alpha_num;
        disp_frame_ms += (tgt.frame_ms - disp_frame_ms) * alpha_num;
        disp_low1_fps += (tgt.low1_fps - disp_low1_fps) * alpha_num;
        disp_trend *= 1.0 - alpha_trend;
        let tgt_tail = tgt.history[0].last().copied().unwrap_or(0.0);
        disp_tail += (tgt_tail - disp_tail) * alpha_tail;

        let settled = (tgt.fps - disp_fps).abs() < 0.2
            && (tgt.screen_fps - disp_screen_fps).abs() < 0.2
            && (tgt.frame_ms - disp_frame_ms).abs() < 0.1
            && (tgt.low1_fps - disp_low1_fps).abs() < 0.2
            && disp_trend.abs() < 0.03
            && (tgt_tail - disp_tail).abs() < 0.005;

        let mut frame_snap = tgt.clone();
        if settled {
            frame_snap.trend = 0.0;
            disp_fps = tgt.fps;
            disp_screen_fps = tgt.screen_fps;
            disp_frame_ms = tgt.frame_ms;
            disp_low1_fps = tgt.low1_fps;
            disp_trend = 0.0;
            disp_tail = tgt_tail;
        } else {
            frame_snap.fps = disp_fps;
            frame_snap.screen_fps = disp_screen_fps;
            frame_snap.frame_ms = disp_frame_ms;
            frame_snap.low1_fps = disp_low1_fps;
            frame_snap.trend = disp_trend;
            if let Some(last) = frame_snap.history[0].last_mut() {
                *last = disp_tail;
            }
        }

        let mut canvas = small::paint(&frame_snap, frame_snap.height);
        if frame_snap.mode_medium && crate::light_cache::stats().active {
            paint_rcache_pill(&mut canvas);
        }
        let strip = Arc::new((canvas.w, canvas.h, straight(&canvas.px)));
        let held = RECORDER.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_some() && panel_active(super::perf::size()) {
            super::show_painted_in_corner(shows(strip));
        }

        if settled {
            target = None;
        }
    }
}

/// Premultiplied RGBA bytes as straight-alpha pixels.
fn straight(px: &[u8]) -> Vec<[u8; 4]> {
    px.chunks_exact(4)
        .map(|p| {
            let a = p[3];
            if a == 0 {
                [0, 0, 0, 0]
            } else {
                let un =
                    |c: u8| ((u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a)).min(255) as u8;
                [un(p[0]), un(p[1]), un(p[2]), a]
            }
        })
        .collect()
}

fn shows(strip: Strip) -> super::Painter {
    let painted_for = output();
    Arc::new(move |w, h| {
        OUTPUT.store((u64::from(w) << 32) | u64::from(h), Ordering::Relaxed);
        ((w, h) == painted_for && strip.1 > 0).then(|| (strip.0, strip.1, strip.2.clone()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recorder_with(frames: usize) -> Recorder {
        let (to_paint, _) = std::sync::mpsc::channel();
        Recorder {
            start: Instant::now(),
            minute: (0..frames).map(|i| (i as f64, 10.0)).collect(),
            counts: (0, 0.0, 0),
            last_paint: -1e9,
            last_frame: None,
            history: std::array::from_fn(|_| VecDeque::new()),
            prev_cpu: None,
            cores: 4.0,
            fsr_ver: None,
            last_snapshot: None,
            to_paint,
        }
    }

    #[test]
    fn low_needs_enough_frames() {
        assert!(!recorder_with(0).snapshot(1000.0, 0, false).counted);
        assert!(!recorder_with(1).snapshot(1000.0, 0, false).counted);
        assert!(!recorder_with(99).snapshot(1000.0, 0, false).counted);
        assert!(recorder_with(100).snapshot(1000.0, 0, false).counted);
        let mut r = recorder_with(200);
        r.minute[0].1 = 90.0;
        let snap = r.snapshot(2000.0, 0, true);
        assert_eq!(snap.low1_fps, 20.0);
        assert_eq!(snap.worst_ms, 90.0);
        assert_eq!(snap.history.iter().map(Vec::len).collect::<Vec<_>>(), vec![1, 1, 1, 1]);
    }

    #[test]
    fn latency_summary_surfaces_gpu_pacer_when_reflex_is_inactive() {
        use crate::reflex::Mode;
        assert_eq!(latency_summary_from(true, Some(Mode::Boost), true), ("REFLEX 2 WARP".to_owned(), true));
        assert_eq!(latency_summary_from(false, Some(Mode::Boost), true), ("REFLEX ON + BOOST".to_owned(), true));
        assert_eq!(latency_summary_from(false, Some(Mode::On), true), ("REFLEX ON".to_owned(), true));
        assert_eq!(latency_summary_from(false, None, true), ("GPU PACER".to_owned(), true));
        assert_eq!(latency_summary_from(false, None, false), ("OFF".to_owned(), false));
    }

    #[test]
    fn medium_rcache_pill_paints_in_header_without_changing_dimensions() {
        let has_rgb = |c: &Canvas, y0: u32, y1: u32, target: [u8; 3]| -> bool {
            let y1 = y1.min(c.h);
            for y in y0..y1 {
                for x in 0..c.w {
                    let i = ((y * c.w + x) * 4) as usize;
                    if [c.px[i], c.px[i + 1], c.px[i + 2]] == target && c.px[i + 3] == 255 {
                        return true;
                    }
                }
            }
            false
        };
        let corner = |c: &Canvas, x: u32, y: u32| -> [u8; 4] {
            let i = ((y * c.w + x) * 4) as usize;
            [c.px[i], c.px[i + 1], c.px[i + 2], c.px[i + 3]]
        };

        for height in [720u32, 941, 1080, 1440, 2160] {
            let snap = Snapshot { mode_medium: true, height, ..Snapshot::default() };
            let mut canvas = small::paint(&snap, height);
            let (w, h, k) = (canvas.w, canvas.h, canvas.k);
            let bar_h = ((3.0 * k).round() as u32).max(2);
            let hdr_h = ((22.0 * k).round() as u32).max(16);
            assert!(!has_rgb(&canvas, 0, h, O_GREEN_BG), "baseline medium card should not have O_GREEN_BG");

            paint_rcache_pill(&mut canvas);
            assert_eq!((canvas.w, canvas.h), (w, h), "panel dimensions must not change");
            assert_eq!(corner(&canvas, 0, 0), [0, 0, 0, 0]);
            assert_eq!(corner(&canvas, w - 1, 0), [0, 0, 0, 0]);
            assert_eq!(corner(&canvas, 0, h - 1), [0, 0, 0, 0]);
            assert_eq!(corner(&canvas, w - 1, h - 1), [0, 0, 0, 0]);
            assert!(has_rgb(&canvas, bar_h, bar_h + hdr_h, O_GREEN_BG), "RCache pill missing at {height}p");
            assert!(!has_rgb(&canvas, bar_h + hdr_h, h, O_GREEN_BG), "RCache pill leaked below header at {height}p");
        }
    }

    #[test]
    fn pictures() {
        let Some(dir) = std::env::var_os("VICTORY_PANEL_PICTURES").or_else(|| std::env::var_os("VICTORY_PANEL_PICTURES")) else {
            return;
        };
        for medium in [false, true] {
            for (w, h) in [
                (1280u32, 720u32),
                (1920, 1080),
                (2560, 1440),
                (3840, 2160),
            ] {
                let s = Snapshot {
                    mode_medium: medium,
                    fg_label: "FG 2X",
                    fg_value: "120.0 FPS".to_owned(),
                    fg_active: true,
                    screen_fps: 120.0,
                    height: h,
                    ..Snapshot::default()
                };
                let canvas = small::paint(&s, h);
                let shown = straight(&canvas.px);
                let mut px = vec![[70u8, 80, 90]; (w * h) as usize];
                let (x0, y0) = super::super::panels::place((canvas.w, canvas.h), (w, h), (14 * h).div_ceil(941));
                for y in 0..canvas.h.min(h.saturating_sub(y0)) {
                    for x in 0..canvas.w.min(w.saturating_sub(x0)) {
                        let [r, g, b, a] = shown[(y * canvas.w + x) as usize];
                        let d = &mut px[((y0 + y) * w + x0 + x) as usize];
                        let mix = |o: u8, c: u8| {
                            ((u32::from(c) * u32::from(a) + u32::from(o) * (255 - u32::from(a))) / 255) as u8
                        };
                        *d = [mix(d[0], r), mix(d[1], g), mix(d[2], b)];
                    }
                }
                let tag = if medium { "medium" } else { "small" };
                let mut out = format!("P6 {w} {h} 255\n").into_bytes();
                out.extend(px.iter().flatten());
                std::fs::write(
                    std::path::Path::new(&dir).join(format!("{tag}-{w}x{h}.ppm")),
                    out,
                )
                .expect("written");
            }
        }
    }
}
