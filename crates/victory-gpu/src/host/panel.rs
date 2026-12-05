//! Slim vertical Top-Left F3 stats panel (with 2-minute sparkline graphs),
//! startup notice banner, and F2 performance advisor, rendered with smooth
//! anti-aliased Consolas text, 1px drop shadow, and a Vice City color theme.

use std::sync::{Once, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F2, VK_F3, VK_F6, VK_F7};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use super::font::{Canvas, Rgb, blend_rgb, bpp, theme};
use super::{Host, HostList, transition};

const EVERY: Duration = Duration::from_millis(500);
const UPLOADS: usize = 4;
const GRAPHS: usize = 4;
const HISTORY: usize = 190;

fn asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_PANEL"))
}

pub(super) fn shown() -> &'static AtomicBool {
    static SHOWN: OnceLock<AtomicBool> = OnceLock::new();
    SHOWN.get_or_init(|| AtomicBool::new(asked()))
}

fn pressed() -> bool {
    static DOWN: AtomicBool = AtomicBool::new(false);
    // SAFETY: plain virtual-key query.
    let down = unsafe { GetAsyncKeyState(i32::from(VK_F3)) } < 0;
    if DOWN.swap(down, Ordering::Relaxed) || !down {
        return false;
    }
    let mut process = 0;
    // SAFETY: plain foreground window query writing a local u32.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

fn watch_f3() {
    static WATCH: Once = Once::new();
    WATCH.call_once(|| {
        let _ = std::thread::Builder::new().name("panel keys".into()).spawn(|| loop {
            std::thread::sleep(Duration::from_millis(10));
            if pressed() {
                shown().fetch_xor(true, Ordering::Relaxed);
            }
        });
    });
}

fn flush_pressed() -> Option<u8> {
    static DOWN: [AtomicBool; 2] = [const { AtomicBool::new(false) }; 2];
    let mut asked = None;
    let keys = [
        (VK_F6, crate::resource::FLUSH_SOFT),
        (VK_F7, crate::resource::FLUSH_HARD),
    ];
    for (was, (key, kind)) in DOWN.iter().zip(keys) {
        // SAFETY: plain virtual-key query.
        let down = unsafe { GetAsyncKeyState(i32::from(key)) } < 0;
        if !was.swap(down, Ordering::Relaxed) && down {
            asked = Some(kind);
        }
    }
    let kind = asked?;
    let mut process = 0;
    // SAFETY: plain foreground window query writing a local u32.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    (process == std::process::id()).then_some(kind)
}

fn scale_pct(height: u32) -> u32 {
    std::env::var("VICTORY_UI_PCT").ok().and_then(|v| v.parse::<u32>().ok()).filter(|&s| s >= 50).unwrap_or_else(|| ((height * 117) / 1080).clamp(95, 275))
}

#[inline]
fn s(base: u32, pct: u32) -> u32 {
    ((base * pct) + 50) / 100
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Stats,
    Notice(u32, u32),
    Advisor,
}

fn box_size(kind: Kind, pct: u32) -> (u32, u32) {
    match kind {
        Kind::Stats => (s(236, pct).max(176), s(434, pct).max(324)),
        Kind::Notice(cols, lines) => {
            let w = s((cols.max(20) * 9 + 34).min(572), pct).max(228);
            let h = s(lines.max(1) * 20 + 24, pct).max(44);
            (w, h)
        }
        Kind::Advisor => (s(620, pct).max(428), s(180, pct).max(130)),
    }
}

#[derive(Clone)]
enum StatRow {
    Metric { label: &'static str, value: String, color: Rgb, bold: bool, small: bool },
    Divider,
}

#[derive(Clone, Copy, Default)]
struct Counters([u64; COUNTERS]);

const COUNTERS: usize = 13;

impl Counters {
    fn now() -> Counters {
        use super::{CARD_CLOCK_US, COPY_BACK, PREPARING};
        #[cfg(feature = "diagnostics")]
        let recording = crate::copystat::peek(crate::copystat::C::RecordNs);
        #[cfg(not(feature = "diagnostics"))]
        let recording = 0;
        let get = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        Counters([
            super::worked(),
            get(&CARD_CLOCK_US[0]),
            get(&CARD_CLOCK_US[1]),
            get(&CARD_CLOCK_US[2]),
            get(&PREPARING[3]),
            get(&COPY_BACK[0]),
            get(&COPY_BACK[1]),
            get(&crate::shadow::CARD_STATS[0]),
            crate::draw::dropped_all(),
            recording,
            crate::draw::drawn(),
            crate::draw::dropped_unconverted(),
            crate::draw::dropped_deferred(),
        ])
    }

    fn since(self, before: Counters, frames: f64) -> [f64; COUNTERS] {
        let mut out = [0.0; COUNTERS];
        for (i, out) in out.iter_mut().enumerate() {
            let (was, is) = (before.0[i], self.0[i]);
            *out = if is >= was { is - was } else { is } as f64 / frames;
        }
        out
    }
}

pub(super) fn process_memory() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: current process handle and properly sized `PROCESS_MEMORY_COUNTERS`.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    (c.WorkingSetSize as u64, c.PagefileUsage as u64)
}

fn pc_memory() -> (u64, u64, u64) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain Win32 struct, zero-initialised before setting `dwLength`.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: `m` is valid and `dwLength` matches `MEMORYSTATUSEX`.
    unsafe { GlobalMemoryStatusEx(&mut m) };
    (m.ullAvailPhys, m.ullTotalPhys, m.ullAvailPageFile)
}

fn cpu_times() -> (u64, u64, u64) {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes, GetSystemTimes};
    let t = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    let z = || FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut exited, mut kernel, mut user) = (z(), z(), z(), z());
    // SAFETY: current process handle and four stack `FILETIME` out-pointers.
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) };
    let (mut idle, mut sys_kernel, mut sys_user) = (z(), z(), z());
    // SAFETY: three stack `FILETIME` out-pointers.
    unsafe { GetSystemTimes(&mut idle, &mut sys_kernel, &mut sys_user) };
    (t(kernel) + t(user), t(idle), t(sys_kernel) + t(sys_user))
}

fn cpu_percent(before: (u64, u64, u64), now: (u64, u64, u64), seconds: f64, cores: f64) -> (f64, f64) {
    let ours = now.0.saturating_sub(before.0) as f64 / 1e7;
    let game = 100.0 * ours / (seconds * cores).max(1e-9);
    let (idle, all) = (now.1.saturating_sub(before.1) as f64, now.2.saturating_sub(before.2) as f64);
    let pc = if all > 0.0 { 100.0 * (all - idle) / all } else { 0.0 };
    (game.clamp(0.0, 100.0), pc.clamp(0.0, 100.0))
}

#[derive(Clone, Copy, Default)]
struct Pc {
    cpu_game: f64,
    cpu_pc: f64,
    free: u64,
    total: u64,
    commit_left: u64,
}

/// The NVIDIA Reflex row: off, or on/boost (with the latest PCL sim-to-GPU latency when available).
fn reflex_row(reading: crate::streamline::ReflexReading) -> StatRow {
    use crate::streamline::{ReflexMode, ReflexReading};
    match reading {
        ReflexReading::Off => StatRow::Metric {
            label: "REFLEX",
            value: "OFF".to_owned(),
            color: theme::MUTED,
            bold: false,
            small: false,
        },
        ReflexReading::Active { mode, latency_us } => {
            let mode_text = match mode {
                ReflexMode::Boost => "ON + BOOST",
                ReflexMode::On | ReflexMode::Off => "ON",
            };
            let value = match latency_us {
                Some(us) => format!("{mode_text}  {:.1} MS", us as f64 / 1e3),
                None => mode_text.to_owned(),
            };
            StatRow::Metric {
                label: "REFLEX",
                value,
                color: theme::MINT,
                bold: true,
                small: false,
            }
        }
    }
}

fn framegen_display(reading: crate::streamline::FramegenReading, fsr_ml_active: bool, fps: f64) -> (&'static str, String, Rgb) {
    match reading {
        crate::streamline::FramegenReading::Off => ("FG", "OFF".to_owned(), theme::MUTED),
        crate::streamline::FramegenReading::Dlss(None) => ("FG", "WAIT".to_owned(), theme::AMBER),
        crate::streamline::FramegenReading::Dlss(Some(per)) => {
            let lbl = match per {
                2 => "FG 2X",
                3 => "FG 3X",
                4 => "FG 4X",
                5 => "FG 5X",
                6 => "FG 6X",
                _ => "FG",
            };
            (lbl, format!("{:.1} FPS", fps * f64::from(per)), theme::MINT)
        }
        crate::streamline::FramegenReading::Fsr => {
            let lbl = if fsr_ml_active { "FSR4 2X" } else { "FSR3 2X" };
            (lbl, format!("{:.1} FPS", fps * 2.0), theme::MINT)
        }
        crate::streamline::FramegenReading::Mvfg(per) => {
            let lbl = match per {
                2 => "MVFG 2X",
                3 => "MVFG 3X",
                4 => "MVFG 4X",
                _ => "MVFG",
            };
            (lbl, format!("{:.1} FPS", fps * f64::from(per)), theme::MINT)
        }
        crate::streamline::FramegenReading::Ditto => ("DITTO 2X", format!("{:.1} FPS", fps * 2.0), theme::MINT),
    }
}

fn upscaler_label(ditto: bool, pc_fsr: bool, provider: Option<&str>) -> &'static str {
    if ditto {
        "DITTO"
    } else if pc_fsr {
        match provider {
            Some(v) if v.starts_with("4.") => "FSR4",
            Some(v) if v.starts_with("3.") => "FSR3",
            _ => "FSR",
        }
    } else {
        "DLSS"
    }
}

fn upscaler_value(
    last: Option<(&'static str, [u32; 2], [u32; 2], Option<char>)>,
    output: (u32, u32),
    ditto: bool,
    pc_fsr: bool,
    provider: Option<&str>,
) -> String {
    match last {
        Some((mode, _, _, Some(preset))) => format!("{} ({preset})", mode.to_ascii_uppercase()),
        Some((mode, _, _, None)) => {
            let upper = if (pc_fsr || ditto) && mode.eq_ignore_ascii_case("DLAA") {
                "NATIVE AA".to_owned()
            } else {
                mode.to_ascii_uppercase()
            };
            if pc_fsr && !ditto && let Some(ver) = provider.filter(|v| !v.is_empty()) && upper.len() <= 12 {
                format!("{upper} ({ver})")
            } else {
                upper
            }
        }
        None => format!("OFF {}P", output.1),
    }
}

/// Per-frame copy-back duration in milliseconds (`c[5]` is `COPY_BACK[0]` in microseconds;
/// `c[6]` is `COPY_BACK[1]` in bytes).
fn copy_back_ms(c: &[f64; COUNTERS]) -> f64 {
    c[5] / 1e3
}

fn build_rows(c: &[f64; COUNTERS], ms: f64, worst: f64, cost: f64, pc: Pc, output: (u32, u32), host: &Host) -> Vec<StatRow> {
    let gb = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
    let (_, private) = process_memory();
    let [budget, used, _, shared] = host.video_memory().unwrap_or_default();
    let idle = (c[1] / 1e3).min(ms);
    let fps = 1e3 / ms.max(0.001);
    let (fg_lbl, fg_val, fg_col) = framegen_display(
        crate::streamline::framegen_reading(),
        crate::streamline::fsr::ml_active(),
        fps,
    );
    let ditto = crate::streamline::fsr::ditto_upscale_asked();
    let pc_fsr = crate::streamline::fsr::pc_asked();
    let provider = crate::streamline::host_upscale_provider();
    let dlss_lbl = upscaler_label(ditto, pc_fsr, provider.as_deref());
    let dlss_val = upscaler_value(
        crate::streamline::upscaled_lately(),
        output,
        ditto,
        pc_fsr,
        provider.as_deref(),
    );
    let ray_mode = crate::hwrt::active_mode();
    let (rt_val, rt_col, rt_bold) = match ray_mode {
        crate::hwrt::Mode::Hardware => ("HARDWARE (DXR)".to_owned(), theme::PINK, true),
        crate::hwrt::Mode::Software => ("SOFTWARE".to_owned(), theme::PINK, true),
        crate::hwrt::Mode::Off => ("OFF".to_owned(), theme::MUTED, false),
    };
    let vram_col = if budget > 0 && (used as f64 / budget as f64) > 0.85 { theme::CORAL } else { theme::TEXT };
    let drop_col = if c[8] >= 1.0 { theme::CORAL } else { theme::MINT };
    let free_col = if pc.free < (3u64 << 30) { theme::AMBER } else { theme::TEXT };

    vec![
        StatRow::Metric { label: "FPS", value: format!("{fps:.1}"), color: theme::CYAN, bold: true, small: false },
        StatRow::Metric { label: "FRAME", value: format!("{ms:.1} ms"), color: theme::TEXT, bold: false, small: false },
        StatRow::Metric { label: "LONGEST", value: format!("{worst:.0} ms"), color: theme::MUTED, bold: false, small: false },
        StatRow::Metric { label: fg_lbl, value: fg_val, color: fg_col, bold: true, small: false },
        StatRow::Metric { label: dlss_lbl, value: dlss_val, color: theme::CYAN, bold: false, small: false },
        reflex_row(crate::streamline::reflex_reading()),
        StatRow::Metric { label: "RT", value: rt_val, color: rt_col, bold: rt_bold, small: false },
        StatRow::Divider,
        StatRow::Metric { label: "DRAWS", value: format!("{:.0}", c[10]), color: theme::TEXT, bold: false, small: false },
        StatRow::Metric { label: "DROPPED", value: format!("{:.0}", c[8]), color: drop_col, bold: false, small: false },
        StatRow::Metric { label: "SUBMIT BUSY", value: format!("{:.1} ms", c[0] / 1e3), color: theme::TEXT, bold: false, small: false },
        StatRow::Metric { label: "WAITS FOR GPU", value: format!("{:.1} ms", c[3] / 1e3), color: theme::TEXT, bold: false, small: false },
        StatRow::Metric { label: "GPU BUSY", value: format!("{:.1} ms", ms - idle), color: theme::TEXT, bold: false, small: false },
        StatRow::Metric { label: "COPY BACK", value: format!("{:.1} ms", copy_back_ms(c)), color: theme::MUTED, bold: false, small: false },
        StatRow::Divider,
        StatRow::Metric { label: "RAM", value: format!("{:.1} GB", gb(private)), color: theme::TEXT, bold: false, small: false },
        StatRow::Metric { label: "FREE RAM", value: format!("{:.1}/{:.0}G", gb(pc.free), gb(pc.total)), color: free_col, bold: false, small: false },
        StatRow::Metric { label: "VRAM", value: format!("{:.1}/{:.1}G", gb(used), gb(budget)), color: vram_col, bold: false, small: false },
        StatRow::Metric { label: "SHARED", value: format!("{:.1} GB", gb(shared)), color: theme::MUTED, bold: false, small: false },
        StatRow::Metric { label: "CPU", value: format!("{:.0}% / {:.0}%", pc.cpu_game, pc.cpu_pc), color: theme::TEXT, bold: false, small: false },
        StatRow::Metric { label: "COMMIT LEFT", value: format!("{:.1} GB", gb(pc.commit_left)), color: theme::MUTED, bold: false, small: true },
        StatRow::Metric { label: "THIS PANEL", value: format!("{cost:.0} us"), color: theme::MUTED, bold: false, small: true },
    ]
}

fn render_stats(rows: &[StatRow], history: &[Vec<f32>], pct: u32, format: DXGI_FORMAT, pitch: usize) -> Option<Vec<u8>> {
    let (w, h) = box_size(Kind::Stats, pct);
    let mut c = Canvas::new(w, h)?;
    let border = (pct / 100).max(1);
    let bar_h = s(3, pct).max(2);
    let pad_x = s(10, pct) as i32;
    let right_x = w as i32 - pad_x;
    let shadow = (pct / 110).max(1) as i32;
    let f_main = s(12, pct) as i32;
    let f_small = s(10, pct) as i32;
    let row_step = s(15, pct) as i32;
    let small_step = s(13, pct) as i32;

    c.clear(theme::BG);
    let hdr_h = s(22, pct);
    c.fill_rect(border, bar_h, w.saturating_sub(border), bar_h + hdr_h, theme::SURFACE);
    c.fill_rect(border, bar_h + hdr_h, w.saturating_sub(border), bar_h + hdr_h + border, theme::DIVIDER);
    c.stroke_border(border, theme::BORDER);
    c.top_gradient_bar(bar_h, theme::PINK, theme::CYAN);

    c.text(pad_x, (bar_h + s(5, pct)) as i32, "TELEMETRY", "Segoe UI", s(11, pct) as i32, true, theme::TEXT, shadow);
    let badge_w = s(24, pct);
    let badge_h = s(13, pct);
    let bx1 = w.saturating_sub(pad_x as u32);
    let bx0 = bx1.saturating_sub(badge_w);
    let by0 = bar_h + (hdr_h.saturating_sub(badge_h)) / 2;
    c.fill_pill(bx0, by0, bx1, by0 + badge_h, border, theme::WELL, theme::BORDER_SOFT);
    c.text_center(((bx0 + bx1) / 2) as i32, (by0 + s(1, pct)) as i32, "F3", "Consolas", s(9, pct) as i32, true, theme::MUTED, 0);

    let mut y = (bar_h + hdr_h + s(5, pct)) as i32;
    let mut stripe = 0usize;
    for (idx, r) in rows.iter().enumerate() {
        match r {
            StatRow::Metric { label, value, color, bold, small } => {
                let step = if *small { small_step } else { row_step };
                let ry0 = (y - s(1, pct) as i32).max(0) as u32;
                let ry1 = (y + step - s(2, pct) as i32).max(0) as u32;
                if idx == 0 {
                    c.fill_rect(s(6, pct), ry0, w.saturating_sub(s(6, pct)), ry1, theme::SURFACE);
                    c.fill_rect(s(6, pct), ry0, s(8, pct).max(s(6, pct) + border), ry1, theme::CYAN);
                } else if stripe % 2 == 1 {
                    c.fill_rect(s(6, pct), ry0, w.saturating_sub(s(6, pct)), ry1, theme::SURFACE_ALT);
                }
                stripe += 1;
                let fh = if *small { f_small } else { f_main };
                let lcol = if *small { theme::MUTED } else if idx == 0 { theme::TEXT } else { theme::LABEL };
                c.text(pad_x, y, label, "Consolas", fh, idx == 0, lcol, shadow);
                c.text_right(right_x, y, value, "Consolas", fh, *bold, *color, shadow);
                y += step;
            }
            StatRow::Divider => {
                stripe = 0;
                let dy = (y + s(2, pct) as i32).max(0) as u32;
                c.fill_rect(pad_x as u32, dy, w.saturating_sub(pad_x as u32), dy + border, theme::DIVIDER);
                y += s(7, pct) as i32;
            }
        }
    }

    // 4 compact 2-minute sparkline graphs (FPS/60, CPU, RAM, VRAM) with shaded
    // area fill, 50% reference grid line, and bright top cap trace.
    let dy = (y + s(2, pct) as i32).max(0) as u32;
    c.fill_rect(pad_x as u32, dy, w.saturating_sub(pad_x as u32), dy + border, theme::DIVIDER);
    let gx0 = pad_x as u32;
    let gx1 = w.saturating_sub(pad_x as u32);
    let gw = gx1.saturating_sub(gx0).saturating_sub(border * 2);
    let mut gy = dy + s(6, pct);
    let gh = s(15, pct).max(11);
    let ggap = s(4, pct).max(2);
    let g_cols = [theme::CYAN, theme::PINK, theme::AMBER, theme::MINT];
    let g_lbls = ["FPS", "CPU", "RAM", "VRAM"];
    let f_glbl = s(9, pct) as i32;
    let cap_h = s(2, pct).max(1);

    for i in 0..GRAPHS {
        if gy + gh >= h.saturating_sub(border) {
            break;
        }
        c.fill_rect(gx0, gy, gx1, gy + gh, theme::GRAPH_BG);
        let mid_y = gy + gh / 2;
        c.fill_rect(gx0 + border, mid_y, gx1.saturating_sub(border), mid_y + 1, theme::GRAPH_GRID);
        let fill_col = blend_rgb(theme::GRAPH_BG, g_cols[i], 42, 100);
        if let Some(samples) = history.get(i) {
            let n = samples.len();
            if n > 0 && gw > 0 {
                let inner_h = gh.saturating_sub(border * 2).max(1);
                let cols = gw.min(HISTORY as u32);
                for dx in 0..cols {
                    let back = (cols - 1 - dx) as usize;
                    if let Some(&val) = n.checked_sub(1 + back).and_then(|k| samples.get(k)) {
                        let bh = (val.clamp(0.0, 1.0) * inner_h as f32).round() as u32;
                        if bh > 0 {
                            let x = gx1 - border - cols + dx;
                            let top = gy + gh - border - bh;
                            let bot = gy + gh - border;
                            c.fill_rect(x, top, x + 1, bot, fill_col);
                            c.fill_rect(x, top, x + 1, (top + cap_h).min(bot), g_cols[i]);
                        }
                    }
                }
            }
        }
        c.stroke_rect(gx0, gy, gx1, gy + gh, border, theme::BORDER_SOFT);
        let lbl_w = c.measure_text(g_lbls[i], "Consolas", f_glbl, true).max(0) as u32 + s(6, pct);
        c.fill_rect(gx0 + border, gy + border, (gx0 + border + lbl_w).min(gx1 - border), gy + gh - border, theme::WELL);
        c.fill_rect(gx0 + border, gy + border, gx0 + border + s(2, pct).max(1), gy + gh - border, g_cols[i]);
        c.text((gx0 + border + s(3, pct)) as i32, (gy + s(2, pct)) as i32, g_lbls[i], "Consolas", f_glbl, true, theme::TEXT, 0);
        gy += gh + ggap;
    }

    c.pack(format, pitch)
}

fn render_notice(lines: &[String], kind: Kind, pct: u32, format: DXGI_FORMAT, pitch: usize) -> Option<Vec<u8>> {
    let (w, h) = box_size(kind, pct);
    let mut c = Canvas::new(w, h)?;
    let border = (pct / 100).max(1);
    let bar_h = s(3, pct).max(2);
    let stripe_w = s(3, pct).max(2);
    let pad_x = s(16, pct) as i32;
    let shadow = (pct / 110).max(1) as i32;
    let fh = s(13, pct) as i32;
    let step = s(18, pct) as i32;

    c.clear(theme::BG);
    let hdr_bot = (bar_h + s(26, pct)).min(h.saturating_sub(border));
    c.fill_rect(border, bar_h, w.saturating_sub(border), hdr_bot, theme::SURFACE);
    c.fill_rect(border, bar_h, border + stripe_w, h.saturating_sub(border), theme::CYAN);
    c.stroke_border(border, theme::BORDER);
    c.top_gradient_bar(bar_h, theme::PINK, theme::CYAN);

    let mut y = (bar_h + s(9, pct)) as i32;
    for (idx, line) in lines.iter().enumerate() {
        let col = if idx == 0 { theme::CYAN } else { theme::TEXT };
        c.text(pad_x, y, line, "Consolas", fh, idx == 0, col, shadow);
        y += step;
    }
    c.pack(format, pitch)
}

fn render_advisor(lines: &[String], pct: u32, format: DXGI_FORMAT, pitch: usize) -> Option<(Vec<u8>, u32)> {
    let (w, max_h) = box_size(Kind::Advisor, pct);
    let mut c = Canvas::new(w, max_h)?;
    let border = (pct / 100).max(1);
    let bar_h = s(3, pct).max(2);
    let stripe_w = s(3, pct).max(2);
    let pad_x = s(16, pct) as i32;
    let shadow = (pct / 110).max(1) as i32;
    let fh = s(12, pct) as i32;
    let step = s(17, pct) as i32;
    let visible = lines.len().max(1) as u32;
    let draw_h = (bar_h + s(11, pct) + visible * s(17, pct) + s(7, pct)).min(max_h);

    let accent = if lines.iter().any(|l| l.starts_with("WARNING:") || l.starts_with("LIMIT:")) {
        theme::CORAL
    } else if lines.iter().any(|l| l.starts_with("NOTE:")) {
        theme::AMBER
    } else {
        theme::MINT
    };

    c.clear(theme::BG);
    let hdr_bot = (bar_h + s(24, pct)).min(draw_h.saturating_sub(border));
    c.fill_rect(border, bar_h, w.saturating_sub(border), hdr_bot, theme::SURFACE);
    c.fill_rect(border, hdr_bot, w.saturating_sub(border), (hdr_bot + border).min(draw_h), theme::DIVIDER);
    c.fill_rect(border, bar_h, border + stripe_w, draw_h.saturating_sub(border), accent);
    c.stroke_rect(0, 0, w, draw_h, border, theme::BORDER);
    c.top_gradient_bar(bar_h, theme::PINK, theme::CYAN);

    let mut y = (bar_h + s(7, pct)) as i32;
    for (idx, line) in lines.iter().enumerate() {
        let (col, bold) = if idx == 0 {
            (theme::CYAN, true)
        } else if line.starts_with("WARNING:") || line.starts_with("LIMIT:") || line.starts_with("ALSO:") {
            (theme::CORAL, true)
        } else if line.starts_with("  TRY:") {
            (theme::MINT, false)
        } else if line.starts_with("NOTE:") {
            (theme::AMBER, false)
        } else {
            (theme::MUTED, false)
        };
        c.text(pad_x, y, line, "Consolas", fh, bold, col, shadow);
        y += step + if idx == 0 { s(3, pct) as i32 } else { 0 };
    }
    c.pack(format, pitch).map(|pic| (pic, draw_h))
}

struct Buffers {
    format: DXGI_FORMAT,
    pct: u32,
    width: u32,
    height: u32,
    draw_h: u32,
    pitch: u32,
    uploads: Vec<(ID3D12Resource, *mut u8)>,
    card: ID3D12Resource,
    turn: usize,
    fresh: bool,
    used: bool,
}

// SAFETY: D3D12 resources are free-threaded and upload pointers are only written under the presenter lock.
unsafe impl Send for Buffers {}

impl Buffers {
    fn new(host: &Host, kind: Kind, format: DXGI_FORMAT, pct: u32) -> Option<Buffers> {
        let (width, height) = box_size(kind, pct);
        let pitch = (width * bpp(format)?).next_multiple_of(256);
        let bytes = u64::from(pitch) * u64::from(height);
        let uploads = (0..UPLOADS).map(|_| host.upload_buffer(bytes)).collect::<Option<Vec<_>>>()?;
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut card: Option<ID3D12Resource> = None;
        // SAFETY: valid D3D12 device, heap properties, and buffer descriptor.
        unsafe {
            host.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut card)
                .ok()?;
        }
        Some(Buffers { format, pct, width, height, draw_h: height, pitch, uploads, card: card?, turn: 0, fresh: false, used: false })
    }

    fn upload(&mut self, picture: Vec<u8>) {
        self.turn = (self.turn + 1) % UPLOADS;
        // SAFETY: the ring holds mapped upload buffers of at least `picture.len()` bytes not read for several frames.
        unsafe { std::ptr::copy_nonoverlapping(picture.as_ptr(), self.uploads[self.turn].1, picture.len()) };
        self.fresh = true;
    }

    fn copy(&mut self, list: &ID3D12GraphicsCommandList, back: &ID3D12Resource, at: (u32, u32), (width, height): (u32, u32)) {
        if at.0 >= width || at.1 >= height {
            return;
        }
        // SAFETY: open command list, live resources, and bounds checked against `width`/`height`.
        unsafe {
            if std::mem::take(&mut self.fresh) {
                if std::mem::replace(&mut self.used, true) {
                    crate::barstat::rb(list, &[transition(&self.card, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST)]);
                }
                list.CopyResource(&self.card, &self.uploads[self.turn].0);
                crate::barstat::rb(list, &[transition(&self.card, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            }
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&self.card),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: self.format,
                            Width: self.width,
                            Height: self.height,
                            Depth: 1,
                            RowPitch: self.pitch,
                        },
                    },
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(back),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let part = D3D12_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: self.width.min(width - at.0),
                bottom: self.draw_h.min(self.height).min(height - at.1),
                back: 1,
            };
            list.CopyTextureRegion(&to, at.0, at.1, 0, &from, Some(&part));
        }
    }
}

pub(super) struct Panel {
    since: Instant,
    frames: u32,
    last: Instant,
    worst: f64,
    cost: Duration,
    before: Counters,
    rows: Vec<StatRow>,
    changed: bool,
    buffers: Option<Buffers>,
    failed: bool,
    output: (u32, u32),
    history: Vec<Vec<f32>>,
    cpu: Option<((u64, u64, u64), Instant)>,
}

impl Panel {
    pub(super) fn new() -> Panel {
        watch_f3();
        let now = Instant::now();
        Panel {
            since: now,
            frames: 0,
            last: now,
            worst: 0.0,
            cost: Duration::ZERO,
            before: Counters::default(),
            rows: Vec::new(),
            changed: false,
            buffers: None,
            failed: false,
            output: (0, 0),
            history: vec![Vec::new(); GRAPHS],
            cpu: None,
        }
    }

    fn sample(&mut self, fps: f64, host: &Host) -> Pc {
        let now = (cpu_times(), Instant::now());
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
        let (cpu_game, cpu_pc) = match self.cpu.replace(now) {
            Some((before, at)) => cpu_percent(before, now.0, (now.1 - at).as_secs_f64(), cores),
            None => (0.0, 0.0),
        };
        let (free, total, commit_left) = pc_memory();
        let (_, private) = process_memory();
        let [budget, used, ..] = host.video_memory().unwrap_or_default();
        let ratio = |a: u64, b: u64| if b == 0 { 0.0 } else { a as f32 / b as f32 };
        let samples = [(fps / 60.0) as f32, (cpu_game / 100.0) as f32, ratio(private, total), ratio(used, budget)];
        for (graph, sample) in self.history.iter_mut().zip(samples) {
            if graph.len() == HISTORY {
                graph.remove(0);
            }
            graph.push(sample);
        }
        Pc { cpu_game, cpu_pc, free, total, commit_left }
    }

    pub(super) fn frame(&mut self, line: bool) {
        if let Some(kind) = flush_pressed() {
            crate::resource::ask_flush(kind);
        }
        if !shown().load(Ordering::Relaxed) {
            self.frames = 0;
            return;
        }
        let now = Instant::now();
        if self.frames == 0 {
            (self.since, self.last, self.worst, self.before) = (now, now, 0.0, Counters::now());
        }
        self.frames += 1;
        self.worst = self.worst.max((now - self.last).as_secs_f64() * 1e3);
        self.last = now;
        let elapsed = now - self.since;
        if elapsed < EVERY && !(line && elapsed * 2 >= EVERY) {
            return;
        }
        let Some(host) = super::host() else { return };
        let frames = f64::from(self.frames);
        let counters = Counters::now();
        let c = counters.since(self.before, frames);
        self.before = counters;
        let cost = self.cost.as_secs_f64() * 1e6 / frames;
        let ms = elapsed.as_secs_f64() * 1e3 / frames;
        let pc = self.sample(1e3 / ms.max(0.001), host);
        self.rows = build_rows(&c, ms, self.worst, cost, pc, self.output, host);
        self.changed = true;
        (self.since, self.frames, self.worst) = (now, 0, 0.0);
        self.cost = now.elapsed();
    }

    pub(super) fn draw(
        &mut self,
        host: &Host,
        list: &HostList,
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
    ) {
        if !shown().load(Ordering::Relaxed) || self.rows.is_empty() || self.failed {
            return;
        }
        let began = Instant::now();
        self.output = (width, height);
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();
        let pct = scale_pct(height);
        if self.buffers.as_ref().is_none_or(|b| (b.format, b.pct) != (format, pct)) {
            if let Some(old) = self.buffers.take() {
                crate::host::retire(old);
            }
            self.buffers = Buffers::new(host, Kind::Stats, format, pct);
            self.failed = self.buffers.is_none();
            self.changed = true;
        }
        let Some(buffers) = &mut self.buffers else { return };
        if std::mem::take(&mut self.changed)
            && let Some(pic) = render_stats(&self.rows, &self.history, pct, format, buffers.pitch as usize)
        {
            buffers.upload(pic);
        }
        let at = corner(pct, (buffers.width, buffers.height), (width, height), super::menu::hud_right().load(Ordering::Relaxed));
        buffers.copy(&list.list, back, at, (width, height));
        self.cost += began.elapsed();
    }
}

/// Where a box in a top corner lies (the left one, or the right with `right`): its margin
/// from the picture's edges, as far as it fits.
fn corner(pct: u32, (w, h): (u32, u32), (width, height): (u32, u32), right: bool) -> (u32, u32) {
    let margin = s(10, pct);
    (super::menu::hud_x(right, w, width, margin), margin.min(height.saturating_sub(h)))
}

const NOTICE_FOR: Duration = Duration::from_secs(30);
const NOTICE_COLUMNS: u32 = 52;

pub(super) struct Notice {
    lines: Vec<String>,
    kind: Kind,
    since: Option<Instant>,
    buffers: Option<Buffers>,
    written: bool,
    done: bool,
}

impl Notice {
    pub(super) fn new() -> Notice {
        let warmup = super::menu::warmup_seconds().map(super::menu::warmup_notice).unwrap_or_default();
        let mut start = crate::start_notice::lines();
        if !start.is_empty() {
            start.push(String::new());
        }
        let lines: Vec<String> =
            start.into_iter().chain(warmup).chain(crate::streamline::notice()).map(|l| l.to_ascii_uppercase()).collect();
        let columns = lines.iter().map(|l| l.len() as u32).max().unwrap_or(0).min(NOTICE_COLUMNS);
        let kind = Kind::Notice(columns, lines.len() as u32);
        Notice { done: lines.is_empty(), lines, kind, since: None, buffers: None, written: false }
    }

    /// A notice of these lines, shown from its first draw for [`NOTICE_FOR`] (as the start's).
    pub(super) fn of(lines: &[&str]) -> Notice {
        let lines: Vec<String> = lines.iter().map(|l| l.to_ascii_uppercase()).collect();
        let columns = lines.iter().map(|l| l.chars().count() as u32).max().unwrap_or(0).min(NOTICE_COLUMNS);
        let kind = Kind::Notice(columns, lines.len() as u32);
        Notice { done: lines.is_empty(), lines, kind, since: None, buffers: None, written: false }
    }

    /// Whether the notice has not timed out or been hidden yet.
    pub(super) fn showing(&self) -> bool {
        !self.done
    }

    /// Bottom Y coordinate of the notice box on a `height`-tall picture, or 0 when not showing.
    pub(super) fn bottom(&self, height: u32) -> u32 {
        if self.done {
            0
        } else {
            let pct = scale_pct(height);
            s(18, pct) + box_size(self.kind, pct).1 + s(4, pct)
        }
    }

    pub(super) fn draw(&mut self, host: &Host, list: &HostList, back: &ID3D12Resource, (width, height): (u32, u32), format: DXGI_FORMAT) {
        if self.done {
            return;
        }
        let since = *self.since.get_or_insert_with(Instant::now);
        if since.elapsed() > NOTICE_FOR {
            if let Some(old) = self.buffers.take() {
                crate::host::retire(old);
            }
            self.done = true;
            return;
        }
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();
        let pct = scale_pct(height);
        if self.buffers.as_ref().is_none_or(|b| (b.format, b.pct) != (format, pct)) {
            if let Some(old) = self.buffers.take() {
                crate::host::retire(old);
            }
            self.buffers = Buffers::new(host, self.kind, format, pct);
            self.written = false;
            if self.buffers.is_none() {
                self.done = true;
                return;
            }
        }
        let Some(buffers) = &mut self.buffers else { return };
        if !std::mem::replace(&mut self.written, true)
            && let Some(pic) = render_notice(&self.lines, self.kind, pct, format, buffers.pitch as usize)
        {
            buffers.upload(pic);
        }
        let at = (width.saturating_sub(buffers.width) / 2, s(18, pct));
        buffers.copy(&list.list, back, at, (width, height));
    }
}

pub(super) fn advisor_shown() -> &'static AtomicBool {
    static SHOWN: OnceLock<AtomicBool> = OnceLock::new();
    SHOWN.get_or_init(|| AtomicBool::new(crate::switch::on("VICTORY_ADVISOR")))
}

const ADVICE_LINES: usize = 7;

fn f2_pressed() -> bool {
    static DOWN: AtomicBool = AtomicBool::new(false);
    // SAFETY: plain virtual-key query.
    let down = unsafe { GetAsyncKeyState(i32::from(VK_F2)) } < 0;
    if DOWN.swap(down, Ordering::Relaxed) || !down {
        return false;
    }
    let mut process = 0;
    // SAFETY: plain foreground window query writing a local u32.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

const FIRST_START_FOR: Duration = Duration::from_secs(60);
const FIRST_START: [&str; 2] = [
    "SHOWN FOR 1 MINUTE ON THE FIRST START OF A NEW BUILD, TO SAY WHAT",
    "THE GAME IS DOING. KEEP IT ON: F2, OR F1 > WHAT LIMITS FPS (F2)",
];

fn first_start_of_build() -> bool {
    if std::env::var_os("VICTORY_ADVISOR_FIRST").is_some_and(|v| v == "0") {
        return false;
    }
    let base = std::env::var_os("VICTORY_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(|h| std::path::Path::new(&h).join("victory")));
    let Some(base) = base else { return false };
    let build: String = env!("VICTORY_BUILD").chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect();
    let mark = base.join("advisor-shown").join(build);
    if mark.exists() {
        return false;
    }
    let _ = std::fs::create_dir_all(mark.parent().unwrap_or(&mark));
    let _ = std::fs::write(&mark, "the performance explainer was shown on this build's first start\r\n");
    true
}

/// Pipelines compiling at once that auto-show the explainer banner even when
/// `VICTORY_ADVISOR=1` is not set, so a long startup/load stall is visibly explained.
const COMPILE_AUTO_THRESHOLD: u64 = 4;
/// How long foreground/large compile batches must stay busy while frames are
/// still rendering smoothly before popping up the auto-compile banner.
const COMPILE_AUTO_DELAY: Duration = Duration::from_millis(450);

fn auto_compile_active(demanded: u64, making: u64, sustained: Duration, last_fps: f64) -> bool {
    if demanded >= COMPILE_AUTO_THRESHOLD {
        last_fps <= 5.0 || sustained >= COMPILE_AUTO_DELAY
    } else {
        making >= 32 && (last_fps <= 5.0 || sustained >= COMPILE_AUTO_DELAY)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Sample {
    fps: f64,
    ms: f64,
    gpu_ms: f64,
    wait_ms: f64,
    making: u64,
    ready: u64,
    unconverted: f64,
    deferred: f64,
    vram: f64,
    budget: f64,
    cap: f64,
    rays: bool,
    dlss: Option<&'static str>,
    upscaler: &'static str,
    framegen: u32,
    /// What Windows can still promise (RAM plus page file), in GB; `None`: not known.
    commit_left: Option<f64>,
    /// The PC's memory shared with the card: in use and Windows' budget for it, in GB.
    shared: f64,
    shared_budget: f64,
    /// Desktop memory below what its sticks are made for (XMP/EXPO off): (running, made for)
    /// in MT/s ([`super::specs::ram_below_rating`]).
    ram_slow: Option<(u32, u32)>,
}

/// At this share of its budget the memory shared with the card is called nearly full:
/// on a 16 GB PC Windows gives it about 8 GB, and buffers failed with 0x8007000E from
/// 7.4 GB on (#70) while commit was far from its limit.
const SHARED_FULL: f64 = 0.9;

/// Under this much RAM + page file left (GB), the advisor warns first.
const COMMIT_LEFT_LOW_GB: f64 = 2.0;

impl Default for Sample {
    fn default() -> Self {
        Self {
            fps: 0.0,
            ms: 0.0,
            gpu_ms: 0.0,
            wait_ms: 0.0,
            making: 0,
            ready: 0,
            unconverted: 0.0,
            deferred: 0.0,
            vram: 0.0,
            budget: 0.0,
            cap: 0.0,
            rays: false,
            dlss: None,
            upscaler: "DLSS",
            framegen: 0,
            commit_left: None,
            shared: 0.0,
            shared_budget: 0.0,
            ram_slow: None,
        }
    }
}

fn advice(s: &Sample) -> Vec<String> {
    let headline = if s.fps <= 0.0 && s.making > 0 {
        "LOADING - COMPILING SHADERS, NOT FROZEN".to_owned()
    } else if s.making >= COMPILE_AUTO_THRESHOLD {
        format!("{:.0} FPS  ({:.1} MS) - COMPILING SHADERS, NOT FROZEN", s.fps, s.ms)
    } else {
        format!("{:.0} FPS  ({:.1} MS PER FRAME)", s.fps, s.ms)
    };
    let mut out = vec![headline];
    let mut add = |what: String, help: String| {
        if out.len() + 2 <= ADVICE_LINES {
            out.push(what);
            out.push(format!("  TRY: {help}"));
        }
    };
    if let Some(left) = s.commit_left.filter(|&left| left < COMMIT_LEFT_LOW_GB) {
        add(
            format!("WARNING: WINDOWS IS OUT OF MEMORY TO GIVE ({left:.1} GB RAM + PAGE FILE)"),
            // A full drive stops the page file growing; freeing ~30 GB ended crashes (#70).
            "FREE ~30 GB OF DISK FOR THE PAGE FILE, OR CLOSE OTHER APPS".to_owned(),
        );
    }
    if s.shared_budget > 0.0 && s.shared >= s.shared_budget * SHARED_FULL {
        add(
            format!("WARNING: GPU SHARED MEMORY NEARLY FULL ({:.1} OF {:.1} GB)", s.shared, s.shared_budget),
            "LOWER TEXTURE QUALITY OR TURN OFF FRAME GENERATION IN F1".to_owned(),
        );
    }
    let up = if s.upscaler.is_empty() { "DLSS" } else { s.upscaler };
    let capped = s.cap > 0.0 && s.fps >= s.cap * 0.95;
    let gpu = s.gpu_ms >= s.ms * 0.85 || s.wait_ms >= s.ms * 0.25;
    let gpu_help = if s.rays {
        format!("TURN OFF RAY TRACING IN F1, OR PICK A LOWER {up} MODE")
    } else if matches!(s.dlss, Some("quality" | "dlaa") | None) {
        format!("SET {up} TO BALANCED OR PERFORMANCE IN F1")
    } else if s.framegen < 2 {
        "TURN ON FRAME GENERATION IN F1".to_owned()
    } else {
        format!("PICK A LOWER {up} MODE OR A SMALLER RESOLUTION")
    };
    let gpu_line = |lead: &str| format!("{lead}: YOUR GPU IS FULLY BUSY ({:.0} OF EVERY {:.0} MS)", s.gpu_ms, s.ms);
    if s.making > 0 {
        add(
            format!("LIMIT: {} SHADERS STILL COMPILING ({} READY)", s.making, s.ready),
            "WAIT - IT CLEARS BY ITSELF. DO NOT CLOSE THE GAME".to_owned(),
        );
        if gpu && s.fps > 0.0 {
            add(gpu_line("ALSO"), gpu_help);
        }
    } else if capped {
        add(format!("LIMIT: THE FRAME RATE CAP ({:.0} FPS)", s.cap), "RAISE FRAME RATE CAP IN F1".to_owned());
    } else if gpu {
        add(gpu_line("LIMIT"), gpu_help);
    } else {
        let help = if s.framegen < 2 {
            "TURN ON FRAME GENERATION IN F1. LOWER GRAPHICS WILL NOT HELP"
        } else {
            "CLOSE BACKGROUND APPS. LOWER GRAPHICS WILL NOT HELP"
        };
        let idle = (s.ms - s.gpu_ms).max(0.0);
        add(format!("LIMIT: YOUR CPU (THE GPU WAITS {idle:.0} OF EVERY {:.0} MS)", s.ms), help.to_owned());
    }
    if let Some((running, made_for)) = s.ram_slow {
        // The copies to and from the card run at the memory's speed (#suggestions: 2-3 fps).
        add(
            format!("NOTE: YOUR RAM RUNS AT {running} MT/S, ITS STICKS ARE MADE FOR {made_for}"),
            "TURN ON XMP OR EXPO IN YOUR PC'S BIOS, IF THE BOARD HAS IT".to_owned(),
        );
    }
    if s.budget > 0.0 && s.vram >= s.budget * 0.97 {
        add(
            format!("ALSO: VIDEO MEMORY IS FULL ({:.1} OF {:.1} GB)", s.vram, s.budget),
            format!("A LOWER {up} MODE, OR CLOSE APPS THAT USE THE GPU"),
        );
    }
    if s.making == 0 && s.unconverted >= 1.0 {
        add(
            format!("NOTE: {:.0} DRAWS SKIPPED, THEIR SHADERS CANNOT BE CONVERTED YET", s.unconverted),
            "NOTHING ON YOUR SIDE. A LATER BUILD FIXES THESE".to_owned(),
        );
    } else if s.making == 0 && s.deferred >= 1.0 {
        add(
            format!("NOTE: {:.0} DRAWS SKIPPED, SHADERS WAITING ON MEMORY", s.deferred),
            "CLOSE MEMORY-HEAVY APPS OR WAIT A MOMENT".to_owned(),
        );
    }
    out
}

/// Banner lines shown immediately when an active compile burst opens
/// before the 500 ms sampling interval has elapsed.
#[cfg(test)]
fn compile_banner_lines(making: u64, ready: u64) -> Vec<String> {
    compile_banner_lines_at(making, ready, 0.0, 0.0)
}

fn compile_banner_lines_at(making: u64, ready: u64, fps: f64, ms: f64) -> Vec<String> {
    advice(&Sample { making, ready, fps, ms, ..Sample::default() })
}

pub(super) struct Advisor {
    since: Instant,
    frames: u32,
    before: Counters,
    lines: Vec<String>,
    changed: bool,
    buffers: Option<Buffers>,
    failed: bool,
    first: bool,
    first_since: Option<Instant>,
    compiling: bool,
    compile_since: Option<Instant>,
    last_fps: f64,
    last_ms: f64,
}

impl Advisor {
    fn on(&self) -> bool {
        advisor_shown().load(Ordering::Relaxed) || self.first || self.compiling
    }

    fn update_compile_state(&mut self, making: u64, demanded: u64) -> bool {
        let was = self.compiling;
        if demanded >= COMPILE_AUTO_THRESHOLD || making >= 32 {
            let since = *self.compile_since.get_or_insert_with(Instant::now);
            self.compiling = auto_compile_active(demanded, making, since.elapsed(), self.last_fps);
        } else {
            self.compile_since = None;
            self.compiling = false;
        }
        was
    }

    pub(super) fn new() -> Advisor {
        // Read (and logged) at the start, for the F2 note and for logs sent in.
        let _ = super::specs::ram_below_rating();
        Advisor {
            since: Instant::now(),
            frames: 0,
            before: Counters::default(),
            lines: Vec::new(),
            changed: false,
            buffers: None,
            failed: false,
            first: first_start_of_build(),
            first_since: None,
            compiling: false,
            compile_since: None,
            last_fps: 0.0,
            last_ms: 0.0,
        }
    }

    pub(super) fn frame(&mut self) {
        if f2_pressed() {
            let on = !self.on();
            advisor_shown().store(on, Ordering::Relaxed);
            self.first = false;
            self.changed = true;
        }
        if self.first_since.is_some_and(|at| at.elapsed() >= FIRST_START_FOR) {
            self.first = false;
            self.changed = true;
        }
        let making = crate::pipeline::making();
        let demanded = crate::pipeline::demanded_waiting();
        let was_compiling = self.update_compile_state(making, demanded);
        if !self.on() {
            self.frames = 0;
            if was_compiling {
                self.lines.clear();
                self.changed = true;
            }
            return;
        }
        let now = Instant::now();
        if self.frames == 0 {
            (self.since, self.before) = (now, Counters::now());
        }
        self.frames += 1;
        let elapsed = now - self.since;
        if elapsed < EVERY || self.frames < 2 {
            if self.compiling && (!was_compiling || self.lines.is_empty()) {
                self.lines = compile_banner_lines_at(making, crate::pipeline::made_so_far(), self.last_fps, self.last_ms);
                self.changed = true;
            }
            return;
        }
        let Some(host) = super::host() else { return };
        let frames = f64::from(self.frames - 1);
        let counters = Counters::now();
        let c = counters.since(self.before, frames);
        self.before = counters;
        let ms = elapsed.as_secs_f64() * 1e3 / frames;
        let fps = 1e3 / ms.max(0.001);
        self.last_fps = fps;
        self.last_ms = ms;
        let [budget, used, shared_budget, shared] = host.video_memory().unwrap_or_default();
        let gb = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
        let dlss = crate::streamline::upscaled_lately().map(|(mode, ..)| mode);
        let dlss = dlss.and_then(|m| {
            ["quality", "balanced", "performance", "ultraperformance", "dlaa"].into_iter().find(|k| m.eq_ignore_ascii_case(k))
        });
        static HAS_DLSS: OnceLock<bool> = OnceLock::new();
        let has_dlss = *HAS_DLSS.get_or_init(|| crate::streamline::GpuCaps::detect().dlss);
        let upscaler = if crate::streamline::fsr::ditto_upscale_asked() {
            "DITTO"
        } else if crate::streamline::fsr::pc_asked() || !has_dlss {
            "FSR"
        } else {
            "DLSS"
        };
        let cap = std::env::var("VICTORY_MENU_FPS").ok().and_then(|v| v.parse::<f64>().ok()).filter(|&c| c < 1000.0);
        let sample = Sample {
            fps,
            ms,
            gpu_ms: ms - (c[1] / 1e3).min(ms),
            wait_ms: c[3] / 1e3,
            making,
            ready: crate::pipeline::made_so_far(),
            unconverted: c[11],
            deferred: c[12],
            vram: gb(used),
            budget: gb(budget),
            cap: cap.unwrap_or(0.0),
            rays: crate::hwrt::active_mode() != crate::hwrt::Mode::Off,
            dlss,
            upscaler,
            framegen: crate::streamline::shown_per_frame(),
            commit_left: Some(gb(pc_memory().2)),
            shared: gb(shared),
            shared_budget: gb(shared_budget),
            ram_slow: super::specs::ram_below_rating(),
        };
        self.lines = advice(&sample);
        self.changed = true;
        (self.since, self.frames) = (now, 1);
    }

    pub(super) fn draw(
        &mut self,
        host: &Host,
        list: &HostList,
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
        notice_bottom: u32,
    ) {
        let making = crate::pipeline::making();
        let demanded = crate::pipeline::demanded_waiting();
        let was_compiling = self.update_compile_state(making, demanded);
        if self.compiling && (!was_compiling || self.lines.is_empty()) {
            self.lines = compile_banner_lines_at(making, crate::pipeline::made_so_far(), self.last_fps, self.last_ms);
            self.changed = true;
        }
        if !self.on() {
            if was_compiling {
                self.lines.clear();
                self.changed = true;
            }
            return;
        }
        if (!self.compiling && notice_bottom > 0) || self.lines.is_empty() || self.failed {
            return;
        }
        if self.first && self.first_since.is_none() {
            self.first_since = Some(Instant::now());
        }
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();
        let pct = scale_pct(height);
        if self.buffers.as_ref().is_none_or(|b| (b.format, b.pct) != (format, pct)) {
            if let Some(old) = self.buffers.take() {
                crate::host::retire(old);
            }
            self.buffers = Buffers::new(host, Kind::Advisor, format, pct);
            self.failed = self.buffers.is_none();
            self.changed = true;
        }
        let Some(buffers) = &mut self.buffers else { return };
        if std::mem::take(&mut self.changed) {
            let mut lines = self.lines.clone();
            if self.first && !advisor_shown().load(Ordering::Relaxed) {
                lines.extend(FIRST_START.map(str::to_owned));
            }
            if let Some((pic, draw_h)) = render_advisor(&lines, pct, format, buffers.pitch as usize) {
                buffers.draw_h = draw_h;
                buffers.upload(pic);
            }
        }
        let y = if self.compiling { notice_bottom.max(s(10, pct)) } else { s(10, pct) };
        let at = (width.saturating_sub(buffers.width) / 2, y);
        buffers.copy(&list.list, back, at, (width, height));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advisor_compile_banner_reports_ready_and_loading_state() {
        let base = Sample { fps: 60.0, ms: 16.7, gpu_ms: 14.5, vram: 5.0, budget: 10.0, dlss: Some("quality"), ..Sample::default() };
        let compiling = advice(&Sample { making: 247, ready: 1234, gpu_ms: 39.0, ..base });
        assert!(compiling[1].starts_with("LIMIT: 247 SHADERS") && compiling[1].contains("1234 READY") && !compiling.iter().any(|l| l.contains("CPU")), "{compiling:?}");
        let initial = compile_banner_lines(900, 42);
        assert!(initial[0].contains("COMPILING SHADERS") && initial[1].starts_with("LIMIT: 900 SHADERS"), "{initial:?}");
    }

    #[test]
    fn advisor_separates_unconverted_deferred_fsr_and_debounces_gameplay_compiles() {
        let base = Sample { fps: 60.0, ms: 16.7, gpu_ms: 15.0, vram: 5.0, budget: 10.0, dlss: Some("quality"), upscaler: "FSR", ..Sample::default() };
        let fsr = advice(&base);
        assert!(fsr.iter().any(|l| l.contains("FSR") && !l.contains("DLSS")), "{fsr:?}");
        assert!(!fsr.iter().any(|l| l.contains("CANNOT BE CONVERTED") || l.contains("WAITING ON MEMORY")), "{fsr:?}");

        let deferred = advice(&Sample { deferred: 5.0, ..base });
        assert!(deferred.iter().any(|l| l.contains("WAITING ON MEMORY") && !l.contains("CANNOT BE CONVERTED")), "{deferred:?}");

        let unconverted = advice(&Sample { unconverted: 3.0, deferred: 5.0, ..base });
        assert!(unconverted.iter().any(|l| l.contains("CANNOT BE CONVERTED YET")), "{unconverted:?}");

        // Smooth 60 FPS gameplay: background early/mask bursts under delay stay quiet.
        assert!(!auto_compile_active(0, 12, Duration::from_millis(50), 60.0));
        assert!(!auto_compile_active(6, 6, Duration::from_millis(200), 60.0));
        // Sustained foreground stall or initial load/freeze shows the banner cleanly.
        assert!(auto_compile_active(4, 4, COMPILE_AUTO_DELAY, 60.0));
        assert!(auto_compile_active(4, 4, Duration::ZERO, 0.0));
        assert!(auto_compile_active(0, 32, Duration::ZERO, 0.0));
    }

    #[test]
    fn advisor_warns_on_low_commit_and_high_shared_memory() {
        let base = Sample { fps: 60.0, ms: 16.7, gpu_ms: 14.5, vram: 5.0, budget: 10.0, dlss: Some("quality"), ..Sample::default() };
        let commit = advice(&Sample { commit_left: Some(0.3), ..base });
        assert!(
            commit[1].starts_with("WARNING: WINDOWS IS OUT OF MEMORY") && commit[2].contains("PAGE FILE") && commit[2].contains("30 GB"),
            "{commit:?}"
        );
        assert!(!advice(&Sample { commit_left: Some(12.0), ..base }).iter().any(|l| l.contains("PAGE FILE")));

        let shared = advice(&Sample { shared: 7.4, shared_budget: 7.9, ..base });
        assert!(shared[1].starts_with("WARNING: GPU SHARED MEMORY NEARLY FULL (7.4 OF 7.9 GB)"), "{shared:?}");
        assert!(!advice(&Sample { shared: 4.0, shared_budget: 7.9, ..base }).iter().any(|l| l.contains("SHARED MEMORY")));
    }

    #[test]
    fn advisor_notes_slow_desktop_ram() {
        let base = Sample { fps: 30.0, ms: 33.3, gpu_ms: 20.0, vram: 5.0, budget: 10.0, dlss: Some("quality"), ..Sample::default() };
        let slow = advice(&Sample { ram_slow: Some((4800, 6000)), ..base });
        assert!(slow[3].contains("RAM RUNS AT 4800 MT/S, ITS STICKS ARE MADE FOR 6000"), "{slow:?}");
        assert!(slow[4].contains("XMP OR EXPO"), "{slow:?}");
        // No longer than the box already shows (the frame generation help line).
        assert!(slow[3..5].iter().all(|l| l.len() <= slow[2].len()), "{slow:?}");
    }

    #[test]
    fn a_corner_box_stays_in_the_picture() {
        assert_eq!(corner(100, (264, 400), (1920, 1080), false), (10, 10));
        assert_eq!(corner(275, (726, 1100), (3840, 2160), false), (28, 28));
        assert_eq!(corner(100, (264, 400), (268, 300), false), (4, 0));
        assert_eq!(corner(100, (264, 400), (1920, 1080), true), (1920 - 264 - 10, 10));
        assert_eq!(corner(275, (726, 1100), (3840, 2160), true), (3840 - 726 - 28, 28));
        assert_eq!(corner(100, (264, 400), (268, 300), true), (0, 0));
        assert_eq!(corner(100, (264, 400), (200, 300), true), (0, 0));
    }

    #[test]
    fn reflex_status_is_told() {
        use crate::streamline::{ReflexMode, ReflexReading};
        let lv = |row| match row {
            StatRow::Metric { label, value, .. } => (label, value),
            StatRow::Divider => unreachable!(),
        };
        assert_eq!(lv(reflex_row(ReflexReading::Off)), ("REFLEX", "OFF".to_owned()));
        assert_eq!(
            lv(reflex_row(ReflexReading::Active { mode: ReflexMode::On, latency_us: None })),
            ("REFLEX", "ON".to_owned())
        );
        assert_eq!(
            lv(reflex_row(ReflexReading::Active { mode: ReflexMode::On, latency_us: Some(12_400) })),
            ("REFLEX", "ON  12.4 MS".to_owned())
        );
        assert_eq!(
            lv(reflex_row(ReflexReading::Active { mode: ReflexMode::Boost, latency_us: Some(18_700) })),
            ("REFLEX", "ON + BOOST  18.7 MS".to_owned())
        );
    }

    #[test]
    fn fsr4_telemetry_and_copy_back_units_are_accurate() {
        use crate::streamline::FramegenReading;
        let (lbl3, val3, _) = framegen_display(FramegenReading::Fsr, false, 27.0);
        assert_eq!((lbl3, val3.as_str()), ("FSR3 2X", "54.0 FPS"));
        let (lbl4, val4, _) = framegen_display(FramegenReading::Fsr, true, 27.0);
        assert_eq!((lbl4, val4.as_str()), ("FSR4 2X", "54.0 FPS"));

        assert_eq!(upscaler_label(false, true, Some("4.1.2")), "FSR4");
        assert_eq!(upscaler_label(false, true, Some("3.1.6")), "FSR3");
        assert_eq!(upscaler_label(false, true, None), "FSR");
        assert_eq!(upscaler_label(true, true, Some("4.1.2")), "DITTO");
        assert_eq!(upscaler_label(false, false, None), "DLSS");

        assert_eq!(
            upscaler_value(Some(("quality", [1706, 960], [2560, 1440], None)), (2560, 1440), false, true, Some("4.1.2")),
            "QUALITY (4.1.2)"
        );
        assert_eq!(
            upscaler_value(Some(("DLAA", [2560, 1440], [2560, 1440], None)), (2560, 1440), false, true, Some("4.1.2")),
            "NATIVE AA (4.1.2)"
        );
        assert_eq!(
            upscaler_value(Some(("ultra performance", [853, 480], [2560, 1440], None)), (2560, 1440), false, true, Some("4.1.2")),
            "ULTRA PERFORMANCE"
        );
        assert_eq!(
            upscaler_value(Some(("quality", [1706, 960], [2560, 1440], Some('K'))), (2560, 1440), false, false, None),
            "QUALITY (K)"
        );
        assert_eq!(upscaler_value(None, (2560, 1440), false, true, Some("4.1.2")), "OFF 1440P");

        // c[5] is microseconds (6.9 ms), c[6] is bytes (~893 KB); regression for printing 893.1 ms.
        let mut c = [0.0; COUNTERS];
        c[5] = 6_900.0;
        c[6] = 893_100.0;
        assert!((copy_back_ms(&c) - 6.9).abs() < 1e-6);
    }
}
