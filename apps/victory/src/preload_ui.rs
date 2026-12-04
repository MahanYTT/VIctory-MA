//! The window shown while shaders are preloaded (F1's PRELOAD SHADERS, and the preload a
//! start runs by itself): what step it is at, how far, live throughput and smoothed ETA, and
//! two buttons: play now (the preload stops, what it made is kept, and the next preload
//! goes on from there) or quit.
//!
//! The work is `victory preload <folder>` in a process of its own, as before; this
//! reads the lines it prints (they still go to the console window too) and shows them as
//! a double-buffered, DPI-aware dark GDI window. `--all`: every pipeline the title created
//! in earlier runs is made (some 84,000, of which a run draws with about 2,000), not only
//! the ones those runs drew with, so a place seen for the first time has its pipelines
//! made already.
//!
//! Drawn by hand with GDI (`windows-sys` only), so it needs no manifest and no common
//! controls.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Instant;

/// How the preload ended.
pub(crate) enum Outcome {
    /// It ran to its end (or could not be started).
    Finished(std::io::Result<ExitStatus>),
    /// "Play now": stopped by the player; what was made is kept.
    PlayNow,
    /// The window was closed or "Quit" pressed: nothing is started.
    Quit,
}

/// The steps of a preload, as the window names them.
const STEPS: [&str; 3] = [
    "Translating Shaders",
    "Building Pipelines",
    "Building GPU Pipeline Library",
];

/// Compact labels for the segmented step header pills.
const STEP_PILLS: [&str; 3] = [
    "1  Translating Shaders",
    "2  Building Pipelines",
    "3  GPU Pipeline Library",
];

/// Minimum elapsed seconds in a step before showing a smoothed ETA.
const ETA_WARMUP_SECS: f64 = 4.0;
/// Minimum interval between rolling throughput samples.
const RATE_MIN_DT_SECS: f64 = 0.25;
/// Exponential moving average smoothing factor for rolling throughput.
const RATE_EMA_ALPHA: f64 = 0.35;

#[derive(Clone)]
struct Progress {
    /// 0 before the first line, then 1 to 3 ([`STEPS`]).
    step: usize,
    done: u64,
    total: u64,
    /// When the overall preload started, for elapsed `mm:ss`.
    started: Option<Instant>,
    /// When the step's first progress came, for rate and ETA.
    since: Option<Instant>,
    /// Exponentially smoothed rolling throughput (items/sec).
    rate_ema: Option<f64>,
    /// Last `(timestamp, done)` sample used to update `rate_ema`.
    last_sample: Option<(Instant, u64)>,
}

impl Progress {
    const fn empty() -> Self {
        Self {
            step: 0,
            done: 0,
            total: 0,
            started: None,
            since: None,
            rate_ema: None,
            last_sample: None,
        }
    }

    fn with_start(started: Instant) -> Self {
        Self { started: Some(started), ..Self::empty() }
    }
}

static PROGRESS: Mutex<Progress> = Mutex::new(Progress::empty());
/// The preload's process ended by itself.
static ENDED: AtomicBool = AtomicBool::new(false);
/// 0: nothing chosen; 1: play now; 2: quit.
static CHOICE: AtomicU8 = AtomicU8::new(0);
/// The button under the pointer: 0 none, 1 play now, 2 quit.
static HOVER: AtomicU8 = AtomicU8::new(0);

fn progress() -> Progress {
    PROGRESS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Strips ANSI CSI escape sequences (`ESC [ ... <letter>`) from a console line.
fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// The number a line starts with, and the one after ` of `.
fn count_of(line: &str) -> Option<(u64, u64)> {
    let (done, rest) = line.split_once(" of ")?;
    let total: String = rest.chars().take_while(char::is_ascii_digit).collect();
    Some((done.trim().parse().ok()?, total.parse().ok()?))
}

/// The number right before `word` in `line`.
fn number_before(line: &str, word: &str) -> Option<u64> {
    let before = &line[..line.find(word)?];
    let digits: String = before.trim_end().chars().rev().take_while(char::is_ascii_digit).collect();
    digits.chars().rev().collect::<String>().parse().ok()
}

/// Updates `p` with a parsed progress line at timestamp `now`.
fn note_at(line: &str, p: &mut Progress, now: Instant) {
    let clean = strip_ansi(line);
    let line = clean.trim();
    let at = |step: usize, done: u64, total: u64, p: &mut Progress| {
        if p.started.is_none() {
            p.started = Some(now);
        }
        if p.step != step {
            p.since = None;
            p.rate_ema = None;
            p.last_sample = None;
        }
        if p.since.is_none() && done > 0 {
            p.since = Some(now);
            p.last_sample = Some((now, done));
        } else if let Some((prev_t, prev_done)) = p.last_sample {
            if done > prev_done {
                let dt = now.duration_since(prev_t).as_secs_f64();
                if dt >= RATE_MIN_DT_SECS {
                    let instant_rate = (done - prev_done) as f64 / dt;
                    p.rate_ema = Some(match p.rate_ema {
                        Some(ema) => RATE_EMA_ALPHA * instant_rate + (1.0 - RATE_EMA_ALPHA) * ema,
                        None => instant_rate,
                    });
                    p.last_sample = Some((now, done));
                }
            } else if done < prev_done {
                p.since = if done > 0 { Some(now) } else { None };
                p.rate_ema = None;
                p.last_sample = if done > 0 { Some((now, done)) } else { None };
            }
        }
        (p.step, p.done, p.total) = (step, done, total);
    };

    if let Some(rest) = line.split_once(" shaders in the cache, file ").map(|(_, r)| r) {
        if let Some((file, files)) = count_of(rest) {
            at(1, file, files, p);
        }
    } else if line.contains(" shaders in the cache, ") && !line.contains(" do not translate") {
        if let Some(shaders) = number_before(line, " shaders in the cache, ") {
            at(1, shaders, 0, p);
        }
    } else if line.contains(" pipelines known, ") {
        at(2, 0, number_before(line, " to make").unwrap_or(0), p);
    } else if line.starts_with("host pipeline library: making ") || line.starts_with("into the pipeline library: ") {
        at(3, 0, number_before(line, " pipelines").unwrap_or(0), p);
    } else if let Some((done, total)) = count_of(line) {
        let library = line.contains(" in the library");
        if line.split_once(" of ").is_some_and(|(n, _)| n.bytes().all(|b| b.is_ascii_digit())) {
            at(if library { 3 } else { 2 }, done, total, p);
        }
    }
}

/// What a line the preload printed says of its progress.
fn note(line: &str, p: &mut Progress) {
    note_at(line, p, Instant::now());
}

/// `n` with a comma every three digits.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Percentage formatted to one decimal place (`XX.X%`).
fn format_percent(done: u64, total: u64) -> String {
    if total == 0 {
        return "0.0%".to_owned();
    }
    let pct = (done.min(total) as f64 * 100.0) / total as f64;
    format!("{pct:.1}%")
}

/// Duration formatted as `mm:ss` (or `h:mm:ss` once >= 1 hour).
fn format_clock(secs: f64) -> String {
    let total = secs.max(0.0).floor() as u64;
    let hours = total / 3600;
    let mins = (total % 3600) / 60;
    let rem = total % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{rem:02}")
    } else {
        format!("{mins:02}:{rem:02}")
    }
}

/// Rolling throughput in items/sec for the current step, preferring EMA and falling back
/// to the step's average pace once at least 1 second has elapsed.
fn throughput(p: &Progress, now: Instant) -> Option<f64> {
    if let Some(ema) = p.rate_ema
        && ema.is_finite()
        && ema > 0.0
    {
        return Some(ema);
    }
    let secs = now.duration_since(p.since?).as_secs_f64();
    if secs < 1.0 || p.done == 0 {
        return None;
    }
    let rate = p.done as f64 / secs;
    (rate.is_finite() && rate > 0.0).then_some(rate)
}

/// Unit label for throughput and counts in `step`.
fn unit_label(step: usize, has_file_total: bool) -> &'static str {
    match step {
        1 if has_file_total => "files",
        1 => "shaders",
        _ => "pipelines",
    }
}

/// Formats rolling throughput (`142.3 pipelines/s` or `4.2 files/s`).
fn format_rate(rate: f64, step: usize, has_file_total: bool) -> String {
    let unit = unit_label(step, has_file_total);
    if rate >= 100.0 {
        format!("{rate:.0} {unit}/s")
    } else {
        format!("{rate:.1} {unit}/s")
    }
}

/// Smoothed remaining seconds for the current step, once rate has stabilized.
fn eta_secs(p: &Progress, now: Instant) -> Option<f64> {
    let since = p.since?;
    let secs = now.duration_since(since).as_secs_f64();
    if secs < ETA_WARMUP_SECS || p.done == 0 || p.total <= p.done {
        return None;
    }
    let rate = throughput(p, now)?;
    let left = (p.total - p.done) as f64 / rate;
    (left.is_finite() && left >= 0.0).then_some(left)
}

/// Formats remaining time as `~mm:ss remaining` (or `~h:mm:ss remaining`).
fn format_eta(secs: f64) -> String {
    format!("~{} remaining", format_clock(secs.ceil()))
}

/// Pre-formatted telemetry fields rendered by the window.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Telemetry {
    step_title: String,
    count_text: String,
    percent_text: String,
    rate_text: String,
    elapsed_text: String,
    eta_text: String,
}

/// Builds the formatted telemetry snapshot for `p` at `now`.
fn telemetry(p: &Progress, now: Instant) -> Telemetry {
    let elapsed_text = p
        .started
        .or(p.since)
        .map_or_else(|| "00:00".to_owned(), |t| format_clock(now.duration_since(t).as_secs_f64()));

    if p.step == 0 {
        return Telemetry {
            step_title: "Initializing shader cache...".to_owned(),
            count_text: "Scanning existing cache".to_owned(),
            percent_text: "--.-%".to_owned(),
            rate_text: "--".to_owned(),
            elapsed_text,
            eta_text: "Estimating...".to_owned(),
        };
    }

    let step_idx = (p.step - 1).min(STEPS.len() - 1);
    let step_title = format!("Step {} of {}  ·  {}", p.step, STEPS.len(), STEPS[step_idx]);
    let has_file_total = p.step == 1 && p.total > 0;
    let unit = unit_label(p.step, has_file_total);

    let count_text = if p.total > 0 {
        format!("{} / {} {unit}", grouped(p.done), grouped(p.total))
    } else if p.done > 0 {
        format!("{} {unit}", grouped(p.done))
    } else {
        "Counting...".to_owned()
    };

    let percent_text = if p.total > 0 {
        format_percent(p.done, p.total)
    } else {
        "--.-%".to_owned()
    };

    let rate_text = throughput(p, now)
        .map_or_else(|| "--".to_owned(), |r| format_rate(r, p.step, has_file_total));

    let eta_text = if p.total > 0 && p.done >= p.total {
        "Done".to_owned()
    } else {
        eta_secs(p, now).map_or_else(|| "Estimating...".to_owned(), format_eta)
    };

    Telemetry {
        step_title,
        count_text,
        percent_text,
        rate_text,
        elapsed_text,
        eta_text,
    }
}

/// Runs the preload of `folder` with `program` and shows its window until it ends or the
/// player chooses. Without a window (none could be made) it runs to its end as before.
pub(crate) fn run(program: &Path, folder: &Path) -> Outcome {
    *PROGRESS.lock().unwrap_or_else(|e| e.into_inner()) = Progress::with_start(Instant::now());
    ENDED.store(false, Ordering::Relaxed);
    CHOICE.store(0, Ordering::Relaxed);
    HOVER.store(0, Ordering::Relaxed);
    let child = Command::new(program)
        .arg("preload")
        .arg(folder)
        // Its own lines in this window; the start's log is the title's.
        .env_remove("VICTORY_LOG_FILE")
        .stdout(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(e) => return Outcome::Finished(Err(e)),
    };
    let reader = child.stdout.take().map(|out| {
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                println!("{line}");
                note(&line, &mut PROGRESS.lock().unwrap_or_else(|e| e.into_inner()));
            }
            ENDED.store(true, Ordering::Relaxed);
        })
    });
    window::show();
    let choice = CHOICE.load(Ordering::Relaxed);
    if choice != 0 && !ENDED.load(Ordering::Relaxed) {
        // The preload makes pipelines in processes of its own: all of them go.
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = child.kill();
    }
    let status = child.wait();
    if let Some(reader) = reader {
        let _ = reader.join();
    }
    match choice {
        1 => Outcome::PlayNow,
        2 => Outcome::Quit,
        _ => Outcome::Finished(status),
    }
}

mod window {
    use super::{CHOICE, ENDED, HOVER, Ordering, STEP_PILLS, progress, telemetry};
    use std::time::Instant;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
        CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, HDC,
        InvalidateRect, PAINTSTRUCT, PS_SOLID, RoundRect, SRCCOPY, SelectObject, SetBkMode,
        SetTextColor,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AdjustWindowRect, CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow,
        DispatchMessageW, GetClientRect, GetMessageW, GetSystemMetrics, IDC_ARROW, KillTimer,
        LoadCursorW, LoadIconW, MSG, PostQuitMessage, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN,
        SW_SHOW, SetForegroundWindow, SetTimer, ShowWindow, TranslateMessage, WM_CLOSE,
        WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_TIMER,
        WNDCLASSEXW, WS_CAPTION, WS_MINIMIZEBOX, WS_SYSMENU,
    };

    /// Logical client area at 96 DPI.
    const SIZE: (i32, i32) = (660, 324);
    const MARGIN: i32 = 28;
    const FOOTER_Y: i32 = 262;

    /// Play now and Quit button rects at 96 DPI: `[left, top, right, bottom]`.
    const PLAY: [i32; 4] = [SIZE.0 - MARGIN - 148, 276, SIZE.0 - MARGIN, 310];
    const QUIT: [i32; 4] = [SIZE.0 - MARGIN - 148 - 10 - 92, 276, SIZE.0 - MARGIN - 148 - 10, 310];

    const DT_LEFT: u32 = 0x0;
    const DT_CENTER: u32 = 0x1;
    const DT_RIGHT: u32 = 0x2;
    const DT_VCENTER: u32 = 0x4;
    const DT_SINGLELINE: u32 = 0x20;
    const DT_NOPREFIX: u32 = 0x800;
    const DT_END_ELLIPSIS: u32 = 0x8000;
    const VK_RETURN: usize = 0x0D;
    const TRANSPARENT_BK: i32 = 1;
    const CLEARTYPE_QUALITY: u32 = 5;

    const fn rgb(r: u32, g: u32, b: u32) -> u32 {
        r | (g << 8) | (b << 16)
    }

    // Modern dark palette
    const BG_CANVAS: u32 = rgb(14, 17, 23);       // #0E1117
    const BG_ELEVATED: u32 = rgb(22, 27, 34);     // #161B22
    const BG_HOVER: u32 = rgb(33, 40, 50);        // #212832
    const BORDER: u32 = rgb(38, 44, 54);          // #262C36
    const ACCENT: u32 = rgb(59, 130, 246);        // #3B82F6
    const ACCENT_BRIGHT: u32 = rgb(96, 165, 250); // #60A5FA
    const PILL_ACTIVE_BG: u32 = rgb(22, 37, 61);  // #16253D
    const PILL_DONE_BG: u32 = rgb(16, 38, 32);    // #102620
    const DONE_GREEN: u32 = rgb(16, 185, 129);    // #10B981
    const TEXT_PRIMARY: u32 = rgb(240, 246, 252); // #F0F6FC
    const TEXT_SECONDARY: u32 = rgb(139, 148, 158); // #8B949E
    const TEXT_MUTED: u32 = rgb(110, 118, 129);   // #6E7681
    const TEXT_ON_ACCENT: u32 = rgb(255, 255, 255);

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn system_dpi() -> i32 {
        // SAFETY: plain Win32 query.
        (unsafe { GetDpiForSystem() } as i32).max(96)
    }

    fn window_dpi(hwnd: HWND) -> i32 {
        if hwnd.is_null() {
            return system_dpi();
        }
        // SAFETY: `hwnd` is a valid window handle checked non-null above.
        let d = unsafe { GetDpiForWindow(hwnd) } as i32;
        if d >= 96 { d } else { system_dpi() }
    }

    fn scaled(v: i32, dpi: i32) -> i32 {
        (v * dpi + 48) / 96
    }

    fn rect(at: [i32; 4], dpi: i32) -> RECT {
        RECT {
            left: scaled(at[0], dpi),
            top: scaled(at[1], dpi),
            right: scaled(at[2], dpi),
            bottom: scaled(at[3], dpi),
        }
    }

    /// The button at a point of the client area (pixels): 1 play now, 2 quit, 0 neither.
    fn button_at(hwnd: HWND, x: i32, y: i32) -> u8 {
        let dpi = window_dpi(hwnd);
        let inside = |r: RECT| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
        if inside(rect(PLAY, dpi)) {
            1
        } else if inside(rect(QUIT, dpi)) {
            2
        } else {
            0
        }
    }

    /// # Safety
    /// `dc` is a valid device context.
    unsafe fn fill(dc: HDC, r: &RECT, colour: u32) {
        // SAFETY: `dc` is a valid DC and `r` is a valid rectangle.
        unsafe {
            let brush = CreateSolidBrush(colour);
            FillRect(dc, r, brush);
            DeleteObject(brush);
        }
    }

    /// # Safety
    /// `dc` is a valid device context.
    unsafe fn round_box(dc: HDC, r: &RECT, fill_colour: u32, border_colour: u32, radius: i32) {
        // SAFETY: `dc` is a valid DC; created GDI objects are deselected and deleted before returning.
        unsafe {
            let brush = CreateSolidBrush(fill_colour);
            let pen = CreatePen(PS_SOLID, 1, border_colour);
            let old_brush = SelectObject(dc, brush);
            let old_pen = SelectObject(dc, pen);
            RoundRect(dc, r.left, r.top, r.right, r.bottom, radius, radius);
            SelectObject(dc, old_brush);
            SelectObject(dc, old_pen);
            DeleteObject(brush);
            DeleteObject(pen);
        }
    }

    /// # Safety
    /// `dc` is a valid device context.
    #[allow(clippy::too_many_arguments)]
    unsafe fn text(
        dc: HDC,
        face_name: &str,
        what: &str,
        at: [i32; 4],
        size: i32,
        weight: i32,
        colour: u32,
        format: u32,
        dpi: i32,
    ) {
        // SAFETY: `dc` is a valid DC; font handle is deselected and deleted before returning.
        unsafe {
            let face = wide(face_name);
            let font = CreateFontW(
                -scaled(size, dpi),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                1,
                0,
                0,
                CLEARTYPE_QUALITY,
                0,
                face.as_ptr(),
            );
            let old = SelectObject(dc, font);
            SetTextColor(dc, colour);
            let mut r = rect(at, dpi);
            let w = wide(what);
            DrawTextW(dc, w.as_ptr(), -1, &mut r, format | DT_SINGLELINE | DT_NOPREFIX);
            SelectObject(dc, old);
            DeleteObject(font);
        }
    }

    /// # Safety
    /// `dc` is a valid off-screen device context sized to `client`.
    unsafe fn paint(dc: HDC, client: &RECT, dpi: i32) {
        let p = progress();
        let now = Instant::now();
        let t = telemetry(&p, now);
        let hover = HOVER.load(Ordering::Relaxed);
        let right = SIZE.0 - MARGIN;
        let inner_w = right - MARGIN;

        // SAFETY: caller guarantees `dc` is a valid DC sized to `client`.
        unsafe {
            // Base canvas
            fill(dc, client, BG_CANVAS);
            // Electric blue top accent bar
            fill(dc, &RECT { left: 0, top: 0, right: client.right, bottom: scaled(3, dpi) }, ACCENT);
            SetBkMode(dc, TRANSPARENT_BK);

            // Header: title + percentage readout
            text(dc, "Segoe UI Semibold", "Preparing Shaders", [MARGIN, 18, right - 110, 48], 22, 600, TEXT_PRIMARY, DT_LEFT, dpi);
            text(dc, "Consolas", &t.percent_text, [right - 110, 20, right, 48], 21, 700, ACCENT_BRIGHT, DT_RIGHT, dpi);

            // Segmented step header pills (Steps 1..3)
            let gap = 10;
            let pill_w = (inner_w - gap * 2) / 3;
            let pill_top = 56;
            let pill_bot = 84;
            for (idx, label) in STEP_PILLS.iter().enumerate() {
                let step_num = idx + 1;
                let left = MARGIN + idx as i32 * (pill_w + gap);
                let pill_rect = rect([left, pill_top, left + pill_w, pill_bot], dpi);
                let (bg, border_c, fg) = if p.step > step_num {
                    (PILL_DONE_BG, DONE_GREEN, DONE_GREEN)
                } else if p.step == step_num {
                    (PILL_ACTIVE_BG, ACCENT, TEXT_PRIMARY)
                } else {
                    (BG_ELEVATED, BORDER, TEXT_MUTED)
                };
                round_box(dc, &pill_rect, bg, border_c, scaled(10, dpi));
                text(
                    dc,
                    "Segoe UI Semibold",
                    label,
                    [left + 8, pill_top, left + pill_w - 8, pill_bot],
                    12,
                    600,
                    fg,
                    DT_CENTER | DT_VCENTER | DT_END_ELLIPSIS,
                    dpi,
                );
            }

            // Active step subtitle
            text(
                dc,
                "Segoe UI",
                &t.step_title,
                [MARGIN, 96, right, 118],
                14,
                400,
                TEXT_SECONDARY,
                DT_LEFT | DT_END_ELLIPSIS,
                dpi,
            );

            // Progress bar track + active fill + subtle highlight strip
            let bar = rect([MARGIN, 124, right, 138], dpi);
            let bar_r = scaled(7, dpi);
            round_box(dc, &bar, BG_ELEVATED, BORDER, bar_r);
            if p.total > 0 && p.done > 0 {
                let track_w = (bar.right - bar.left - 2).max(0);
                let fill_w = (i64::from(track_w) * p.done.min(p.total) as i64 / p.total as i64) as i32;
                if fill_w > 0 {
                    let fill_rect = RECT {
                        left: bar.left + 1,
                        top: bar.top + 1,
                        right: (bar.left + 1 + fill_w).min(bar.right - 1),
                        bottom: bar.bottom - 1,
                    };
                    round_box(dc, &fill_rect, ACCENT, ACCENT, scaled(6, dpi));
                    // Subtle top highlight strip on the active fill
                    let hi_h = scaled(2, dpi).max(1);
                    let hi_rect = RECT {
                        left: fill_rect.left + scaled(2, dpi),
                        top: fill_rect.top + 1,
                        right: (fill_rect.right - scaled(2, dpi)).max(fill_rect.left + 1),
                        bottom: (fill_rect.top + 1 + hi_h).min(fill_rect.bottom),
                    };
                    if hi_rect.right > hi_rect.left {
                        fill(dc, &hi_rect, ACCENT_BRIGHT);
                    }
                }
            }

            // Elevated live telemetry card (4 columns: Processed, Rate, Elapsed, ETA)
            let card = rect([MARGIN, 152, right, 214], dpi);
            round_box(dc, &card, BG_ELEVATED, BORDER, scaled(8, dpi));
            let col_w = inner_w / 4;
            let cols = [
                ("PROCESSED", t.count_text.as_str(), TEXT_PRIMARY),
                ("THROUGHPUT", t.rate_text.as_str(), ACCENT_BRIGHT),
                ("ELAPSED", t.elapsed_text.as_str(), TEXT_PRIMARY),
                ("ESTIMATED LEFT", t.eta_text.as_str(), TEXT_PRIMARY),
            ];
            for (i, (label, val, val_col)) in cols.iter().enumerate() {
                let x0 = MARGIN + i as i32 * col_w;
                let x1 = if i == 3 { right } else { x0 + col_w };
                if i > 0 {
                    let div_x = scaled(x0, dpi);
                    fill(
                        dc,
                        &RECT {
                            left: div_x,
                            top: scaled(162, dpi),
                            right: div_x + 1,
                            bottom: scaled(204, dpi),
                        },
                        BORDER,
                    );
                }
                text(dc, "Segoe UI Semibold", label, [x0 + 12, 161, x1 - 8, 177], 10, 600, TEXT_MUTED, DT_LEFT, dpi);
                text(dc, "Consolas", val, [x0 + 12, 181, x1 - 8, 203], 13, 600, *val_col, DT_LEFT | DT_END_ELLIPSIS, dpi);
            }

            // Helper description above footer
            text(
                dc,
                "Segoe UI",
                "Built once so the game does not hitch while you play. Play now keeps everything built so far.",
                [MARGIN, 228, right, 248],
                12,
                400,
                TEXT_MUTED,
                DT_LEFT | DT_END_ELLIPSIS,
                dpi,
            );

            // Elevated footer bar with hairline top border
            fill(dc, &RECT { left: 0, top: scaled(FOOTER_Y, dpi), right: client.right, bottom: client.bottom }, BG_ELEVATED);
            fill(
                dc,
                &RECT {
                    left: 0,
                    top: scaled(FOOTER_Y, dpi),
                    right: client.right,
                    bottom: scaled(FOOTER_Y, dpi) + 1,
                },
                BORDER,
            );

            // Left footer hint
            text(dc, "Segoe UI", "VIctory-MA Shader Preload", [MARGIN, 282, QUIT[0] - 12, 304], 12, 400, TEXT_MUTED, DT_LEFT, dpi);

            // Quit button (outlined secondary)
            let quit = rect(QUIT, dpi);
            let quit_bg = if hover == 2 { BG_HOVER } else { BG_CANVAS };
            let quit_border = if hover == 2 { TEXT_SECONDARY } else { BORDER };
            round_box(dc, &quit, quit_bg, quit_border, scaled(6, dpi));
            text(dc, "Segoe UI Semibold", "Quit", QUIT, 13, 600, TEXT_SECONDARY, DT_CENTER | DT_VCENTER, dpi);

            // Play now button (electric blue primary)
            let play = rect(PLAY, dpi);
            let play_bg = if hover == 1 { ACCENT_BRIGHT } else { ACCENT };
            round_box(dc, &play, play_bg, play_bg, scaled(6, dpi));
            text(dc, "Segoe UI Semibold", "Play now", PLAY, 13, 600, TEXT_ON_ACCENT, DT_CENTER | DT_VCENTER, dpi);
        }
    }

    unsafe extern "system" fn proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        let point = || ((lparam & 0xFFFF) as i16 as i32, (lparam >> 16 & 0xFFFF) as i16 as i32);
        // SAFETY: standard Win32 window procedure arguments; GDI handles are released before returning.
        unsafe {
            match message {
                WM_ERASEBKGND => return 1,
                WM_PAINT => {
                    let mut ps: PAINTSTRUCT = std::mem::zeroed();
                    let dc = BeginPaint(hwnd, &mut ps);
                    let mut client: RECT = std::mem::zeroed();
                    GetClientRect(hwnd, &mut client);
                    let dpi = window_dpi(hwnd);
                    // Double-buffered off-screen paint so updates never flicker.
                    let mem = CreateCompatibleDC(dc);
                    let bitmap = CreateCompatibleBitmap(dc, client.right, client.bottom);
                    let old = SelectObject(mem, bitmap);
                    paint(mem, &client, dpi);
                    BitBlt(dc, 0, 0, client.right, client.bottom, mem, 0, 0, SRCCOPY);
                    SelectObject(mem, old);
                    DeleteObject(bitmap);
                    DeleteDC(mem);
                    EndPaint(hwnd, &ps);
                    return 0;
                }
                WM_TIMER => {
                    if ENDED.load(Ordering::Relaxed) {
                        DestroyWindow(hwnd);
                    } else {
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                    return 0;
                }
                WM_MOUSEMOVE => {
                    let (x, y) = point();
                    let over = button_at(hwnd, x, y);
                    if HOVER.swap(over, Ordering::Relaxed) != over {
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                    return 0;
                }
                WM_LBUTTONUP => {
                    let (x, y) = point();
                    let pressed = button_at(hwnd, x, y);
                    if pressed != 0 {
                        CHOICE.store(pressed, Ordering::Relaxed);
                        DestroyWindow(hwnd);
                    }
                    return 0;
                }
                WM_KEYDOWN if wparam == VK_RETURN => {
                    CHOICE.store(1, Ordering::Relaxed);
                    DestroyWindow(hwnd);
                    return 0;
                }
                WM_CLOSE => {
                    CHOICE.store(2, Ordering::Relaxed);
                    DestroyWindow(hwnd);
                    return 0;
                }
                WM_DESTROY => {
                    KillTimer(hwnd, 1);
                    PostQuitMessage(0);
                    return 0;
                }
                _ => {}
            }
            DefWindowProcW(hwnd, message, wparam, lparam)
        }
    }

    /// Shows the window and returns once it is gone: the preload ended, or a choice was made.
    /// Without a window it waits for the preload's end.
    pub(super) fn show() {
        // SAFETY: a window of our own class on this thread, with its message loop.
        let made = unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let class = wide("VictoryPreload");
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(proc),
                hInstance: instance,
                hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
                // The program's own icon (the first in its resources, `build.rs`).
                hIcon: LoadIconW(instance, std::ptr::without_provenance::<u16>(1)),
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassExW(&wc);
            let dpi = system_dpi();
            let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
            let mut r = RECT { left: 0, top: 0, right: scaled(SIZE.0, dpi), bottom: scaled(SIZE.1, dpi) };
            AdjustWindowRect(&mut r, style, 0);
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            let (x, y) = ((GetSystemMetrics(SM_CXSCREEN) - w) / 2, (GetSystemMetrics(SM_CYSCREEN) - h) / 2);
            let title = wide("VIctory-MA");
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                style,
                x.max(0),
                y.max(0),
                w,
                h,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                println!("(The preload's window could not be made: {}. It goes on here.)", std::io::Error::last_os_error());
            }
            if !hwnd.is_null() {
                SetTimer(hwnd, 1, 250, None);
                ShowWindow(hwnd, SW_SHOW);
                SetForegroundWindow(hwnd);
                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            !hwnd.is_null()
        };
        if !made {
            while !ENDED.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn after(lines_in: &[&str]) -> Progress {
        let mut p = Progress::empty();
        for line in lines_in {
            note(line, &mut p);
        }
        p
    }

    #[test]
    fn a_file_start_line_with_no_shaders_yet_moves_the_window_to_step_one() {
        let line = crate::translate::progress_line(0, (19, 35, 1_000, 3_760), 9.0);
        let p = after(&[&line]);
        assert_eq!((p.step, p.done, p.total), (1, 19, 35));
    }

    #[test]
    fn the_preloads_lines_are_read_as_steps_and_counts() {
        let p = after(&["25000 shaders in the cache, file 812 of 2410 (33 %, 41 % of bytes), 173 s"]);
        assert_eq!((p.step, p.done, p.total), (1, 812, 2410));
        let known = "83559 pipelines known, 83559 to warm, named in 2.1 s (12 have no host pipeline here); 21000 made before by what is in them (marks, on RTX), 40 the same as another, 3 bad; 62500 to make, 10 processes";
        let p = after(&[known]);
        assert_eq!((p.step, p.done, p.total), (2, 0, 62500));
        let p = after(&[known, "3000 of 62500, 95 s"]);
        assert_eq!((p.step, p.done, p.total), (2, 3000, 62500));
        let p = after(&[
            known,
            "3000 of 62500, 95 s",
            "into the pipeline library: 5595 pipelines (loading and slow ones), 8 threads",
            "1000 of 5595 in the library, 12 s",
        ]);
        assert_eq!((p.step, p.done, p.total), (3, 1000, 5595));
        // other lines change nothing
        let p = after(&[known, "pipeline 12 abc: the driver refused it", "every pipeline to make answered after 1 rounds"]);
        assert_eq!((p.step, p.done, p.total), (2, 0, 62500));
    }

    #[test]
    fn ansi_codes_are_stripped_before_parsing() {
        assert_eq!(strip_ansi("\x1b[32m3000 of 62500, 95 s\x1b[0m"), "3000 of 62500, 95 s");
        let p = after(&["\x1b[1;36m25000 shaders in the cache, file 10 of 200 (5 %, 3 % of bytes), 4 s\x1b[0m"]);
        assert_eq!((p.step, p.done, p.total), (1, 10, 200));
    }

    #[test]
    fn formatting_helpers_handle_counts_percents_clocks_and_rates() {
        assert_eq!(grouped(83559), "83,559");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1_000_000), "1,000,000");

        assert_eq!(format_percent(0, 0), "0.0%");
        assert_eq!(format_percent(21000, 84000), "25.0%");
        assert_eq!(format_percent(1, 3), "33.3%");
        assert_eq!(format_percent(100, 50), "100.0%");

        assert_eq!(format_clock(0.0), "00:00");
        assert_eq!(format_clock(65.0), "01:05");
        assert_eq!(format_clock(3661.0), "1:01:01");

        assert_eq!(format_eta(125.0), "~02:05 remaining");
        assert_eq!(format_rate(12.34, 1, true), "12.3 files/s");
        assert_eq!(format_rate(12.34, 1, false), "12.3 shaders/s");
        assert_eq!(format_rate(145.6, 2, false), "146 pipelines/s");
    }

    #[test]
    fn telemetry_tracks_rolling_throughput_elapsed_and_smoothed_eta() {
        let t0 = Instant::now();
        let mut p = Progress::with_start(t0);
        assert_eq!(telemetry(&p, t0).step_title, "Initializing shader cache...");

        note_at("83559 pipelines known, 83559 to warm; 1000 to make, 8 processes", &mut p, t0);
        note_at("100 of 1000, 2 s", &mut p, t0 + Duration::from_secs(2));
        // Too early for ETA (< 4 s in step)
        assert_eq!(telemetry(&p, t0 + Duration::from_secs(3)).eta_text, "Estimating...");

        // Advance 200 pipelines in 4 seconds -> 50 pipelines/s
        note_at("300 of 1000, 6 s", &mut p, t0 + Duration::from_secs(6));
        let snap = telemetry(&p, t0 + Duration::from_secs(6));
        assert_eq!(snap.step_title, "Step 2 of 3  ·  Building Pipelines");
        assert_eq!(snap.count_text, "300 / 1,000 pipelines");
        assert_eq!(snap.percent_text, "30.0%");
        assert_eq!(snap.rate_text, "50.0 pipelines/s");
        assert_eq!(snap.elapsed_text, "00:06");
        // 700 remaining at 50/s = 14s
        assert_eq!(snap.eta_text, "~00:14 remaining");

        // Next sample at 100 pipelines/s -> EMA blends 0.35*100 + 0.65*50 = 67.5 pipelines/s
        note_at("500 of 1000, 8 s", &mut p, t0 + Duration::from_secs(8));
        let snap2 = telemetry(&p, t0 + Duration::from_secs(8));
        assert_eq!(snap2.rate_text, "67.5 pipelines/s");
        assert_eq!(snap2.percent_text, "50.0%");
        assert_eq!(snap2.elapsed_text, "00:08");
        assert_eq!(snap2.eta_text, "~00:08 remaining");
    }

    #[test]
    fn step_change_resets_rate_and_eta() {
        let t0 = Instant::now();
        let mut p = Progress::with_start(t0);
        note_at("100 of 1000, 1 s", &mut p, t0 + Duration::from_secs(1));
        note_at("300 of 1000, 5 s", &mut p, t0 + Duration::from_secs(5));
        assert!(p.rate_ema.is_some());

        note_at("into the pipeline library: 500 pipelines, 8 threads", &mut p, t0 + Duration::from_secs(6));
        assert_eq!(p.step, 3);
        assert_eq!(p.done, 0);
        assert_eq!(p.total, 500);
        assert!(p.rate_ema.is_none());
        assert!(p.since.is_none());
        assert_eq!(telemetry(&p, t0 + Duration::from_secs(6)).step_title, "Step 3 of 3  ·  Building GPU Pipeline Library");
    }
}

#[cfg(test)]
mod demo {
    use super::*;

    /// `VICTORY_PRELOAD_DEMO=<seconds>`: the window with a count that moves, to look at it.
    #[test]
    #[ignore = "opens a window; run with VICTORY_PRELOAD_DEMO"]
    fn the_window_for_a_look() {
        let Some(secs) = std::env::var("VICTORY_PRELOAD_DEMO").ok().and_then(|v| v.parse::<u64>().ok()) else { return };
        ENDED.store(false, Ordering::Relaxed);
        let now = Instant::now();
        let started = now.checked_sub(std::time::Duration::from_secs(640)).unwrap_or(now);
        *PROGRESS.lock().unwrap() = Progress {
            step: 2,
            done: 21000,
            total: 83559,
            started: Some(started),
            since: Some(started),
            rate_ema: Some(160.0),
            last_sample: Some((now, 21000)),
        };
        std::thread::spawn(move || {
            for _ in 0..secs * 4 {
                std::thread::sleep(std::time::Duration::from_millis(250));
                let mut g = PROGRESS.lock().unwrap();
                g.done += 40;
            }
            ENDED.store(true, Ordering::Relaxed);
        });
        window::show();
    }
}
