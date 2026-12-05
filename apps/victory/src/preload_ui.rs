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
//! The window says what the preload is doing as well as how far: the time in the step, a
//! line naming the activity from the last line read (opening the saved library, making
//! pipelines, saving it), and a note when the count has stood still for a minute while the
//! compiles go on. The preload's lines, and what it logs, are also written to
//! `<home>\logs\victory-preload-<time>-<pid>.log`, which a player can attach to a report.
//!
//! Drawn by hand with GDI (`windows-sys` only), so it needs no manifest and no common
//! controls.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::preload_gate::{self, Control};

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
/// A count standing still this long, with compiles going on, gets a note.
const STILL_AFTER: Duration = Duration::from_secs(60);

/// What the preload is doing, from the last line that said.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Activity {
    None,
    /// Opening the saved pipeline library, before the first pipeline is made.
    Opening,
    /// Making pipelines; a slow one takes seconds.
    Building,
    /// Writing the library, the last thing step 3 does.
    Saving,
    /// A save found another VIctory writing the library and was skipped.
    LockHeld,
}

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
    /// When the step began, for the time in it.
    step_since: Option<Instant>,
    /// When the count last changed.
    changed: Option<Instant>,
    /// What the preload is doing now.
    activity: Activity,
    /// A `compile memory` line was seen: the compiles are going on.
    compiling: bool,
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
            step_since: None,
            changed: None,
            activity: Activity::None,
            compiling: false,
            rate_ema: None,
            last_sample: None,
        }
    }

    fn with_start(started: Instant) -> Self {
        Self { started: Some(started), ..Self::empty() }
    }
}

static PROGRESS: Mutex<Progress> = Mutex::new(Progress::empty());
/// The log file of this preload, for the window.
static LOG_PATH: Mutex<String> = Mutex::new(String::new());
/// The line that says the pipeline library was saved was seen (the preload's last step is done).
static SAVED: AtomicBool = AtomicBool::new(false);
/// `VICTORY_PRELOAD_RESUME`: what the last preload left (the window says so), empty when nothing.
static RESUME: Mutex<String> = Mutex::new(String::new());
/// The preload's process ended by itself.
static ENDED: AtomicBool = AtomicBool::new(false);
/// 0: nothing chosen; 1: play now; 2: quit.
static CHOICE: AtomicU8 = AtomicU8::new(0);
/// The button under the pointer: 0 none, 1 play now, 2 quit, 3..=6 load presets, 7 pause/resume.
static HOVER: AtomicU8 = AtomicU8::new(0);
/// The preload's controls (`VICTORY_PRELOAD_CONTROLS=1`): the pipe to its stdin, the load
/// asked for in percent, and whether it is paused. Only the window changes them.
static CONTROL: Mutex<Option<ChildStdin>> = Mutex::new(None);
static LOAD: AtomicUsize = AtomicUsize::new(100);
static PAUSED: AtomicBool = AtomicBool::new(false);

/// Tells the preload (one line on its stdin). A preload that is gone is not an error here.
fn send(control: Control) {
    if let Some(pipe) = CONTROL.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        let _ = writeln!(pipe, "{}", control.line()).and_then(|()| pipe.flush());
    }
}

/// A preset button or the pause button was pressed.
fn control(what: Control) {
    match what {
        Control::Limit(p) => LOAD.store(p, Ordering::Relaxed),
        Control::Pause => PAUSED.store(true, Ordering::Relaxed),
        Control::Go => PAUSED.store(false, Ordering::Relaxed),
    }
    send(what);
}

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
            p.step_since = Some(now);
            p.changed = Some(now);
            p.activity = if step >= 2 { Activity::Building } else { Activity::None };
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
        if (p.done, p.total) != (done, total) {
            p.changed = Some(now);
        }
        (p.step, p.done, p.total) = (step, done, total);
        // A count after "opening" means pipelines are being made.
        if done > 0 && step >= 2 && p.activity == Activity::Opening {
            p.activity = Activity::Building;
        }
    };

    if line.contains("compile memory") {
        p.compiling = true;
    } else if line.contains("could not acquire the writer lock") {
        p.activity = Activity::LockHeld;
    } else if line.starts_with("opening the pipeline library") {
        if p.step < 3 {
            at(3, 0, 0, p);
        }
        p.activity = Activity::Opening;
    } else if line.starts_with("saving the pipeline library") {
        p.activity = Activity::Saving;
    } else if let Some(rest) = line.split_once(" shaders in the cache, file ").map(|(_, r)| r) {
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
        let library = line.contains(" in the library") || line.contains(" in the pipeline library in ");
        if line.split_once(" of ").is_some_and(|(n, _)| n.bytes().all(|b| b.is_ascii_digit())) {
            at(if library { 3 } else { 2 }, done, total, p);
        }
    }
}

/// What a line the preload printed says of its progress.
fn note(line: &str, p: &mut Progress) {
    note_at(line, p, Instant::now());
}

/// The line `warm::into_library` prints once the library is saved: `<made> of <all> in the pipeline library in <s> s`.
fn saved_line(line: &str) -> bool {
    let clean = strip_ansi(line);
    let line = clean.trim();
    line.split_once(" of ").is_some_and(|(n, rest)| {
        n.bytes().all(|b| b.is_ascii_digit()) && !n.is_empty() && rest.contains(" in the pipeline library in ")
    })
}

/// Where the preload stands now, as the record `VICTORY_PRELOAD_RESUME` keeps (`preload_resume`).
pub(crate) fn partial() -> crate::preload_resume::Partial {
    let p = progress();
    crate::preload_resume::Partial {
        step: p.step as u8,
        done: p.done,
        total: p.total,
        finished: SAVED.load(Ordering::Relaxed),
    }
}

/// What the window says of an earlier preload that stopped: "resuming: 63,000 pipelines were left".
pub(crate) fn set_resume(left: Option<crate::preload_resume::Left>) {
    let text = match left {
        Some(l) if l.files => format!("resuming: {} files were left", grouped(l.count)),
        Some(l) => format!("resuming: {} pipelines were left", grouped(l.count)),
        None => "resuming an earlier preload".to_owned(),
    };
    *RESUME.lock().unwrap_or_else(|e| e.into_inner()) = text;
}

/// The line naming what the preload is doing, for the window; `None` when it has nothing
/// to say. After [`STILL_AFTER`] without a new count, while compiles go on, a pipeline in
/// the making is said to be slow, not stuck.
fn activity_line(p: &Progress, now: Instant) -> Option<String> {
    let still = || {
        let quiet = now.duration_since(p.changed?);
        (p.compiling && quiet >= STILL_AFTER).then_some(quiet)
    };
    Some(match p.activity {
        Activity::None => return None,
        Activity::Opening => "Opening the saved pipeline library.".to_owned(),
        Activity::Building => match still() {
            Some(quiet) => format!("Still working: no new count for {} s. Large pipelines take a while.", quiet.as_secs()),
            None => "Making pipelines. A slow one can take seconds.".to_owned(),
        },
        Activity::Saving => "Saving the pipeline library. This can take a minute or more.".to_owned(),
        Activity::LockHeld => "Another VIctory was saving the library, so this save was skipped.".to_owned(),
    })
}

/// The window's hint under the activity line: step 3's pipelines are written to the
/// library only when it finishes, unless `VICTORY_PRELOAD_SAVE_EVERY` saves them on the way.
fn play_hint(p: &Progress, saves_on_the_way: bool) -> &'static str {
    if p.step == 3 && !saves_on_the_way {
        "Play now keeps steps 1 and 2. Step 3 is kept only when it finishes."
    } else {
        "Built once so the game does not hitch while you play. Play now keeps everything built so far."
    }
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

/// Where this preload's log goes: `<home>\logs\victory-preload-<time>-<pid>.log`, the five
/// newest of those kept. `None` when the folder cannot be made (the preload then logs to
/// the console only).
fn log_path() -> Option<std::path::PathBuf> {
    const PREFIX: &str = "victory-preload-";
    let logs = crate::play::home().ok()?.join("logs");
    std::fs::create_dir_all(&logs).ok()?;
    let mut old: Vec<_> = std::fs::read_dir(&logs)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(PREFIX))
        .map(|e| (e.file_name(), e.path()))
        .collect();
    // The stamp in the name sorts by time.
    old.sort();
    for (_, gone) in old.iter().rev().skip(4) {
        let _ = std::fs::remove_file(gone);
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    Some(logs.join(format!("{PREFIX}{}-{}.log", crate::play::stamp(now), std::process::id())))
}

/// True for a stderr line the child's logger wrote (a timestamp first, maybe after colour
/// codes, or its `[log]` note): the child's own log file already has it. Anything else is
/// plain output (`Error: ...`, `Caused by:`, a panic message) that only this side can add.
fn is_logged_by_child(line: &str) -> bool {
    let mut s = line;
    // Colour codes (`ESC [ ... m`) the console layer adds on a pipe.
    while let Some(rest) = s.strip_prefix('\u{1b}') {
        match rest.find('m') {
            Some(end) => s = &rest[end + 1..],
            None => break,
        }
    }
    let s = s.trim_start();
    let b = s.as_bytes();
    let stamp = b.len() > 11
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
        && b[10] == b'T';
    stamp || s.starts_with("[log] ")
}

/// Reads the child's stderr line by line: each line goes to `echo` (the console and the
/// progress), and the plain ones, once, to the log file.
fn read_stderr(err: impl std::io::Read, mut file: Option<std::fs::File>, mut echo: impl FnMut(&str)) {
    for line in BufReader::new(err).lines().map_while(Result::ok) {
        echo(&line);
        if !is_logged_by_child(&line)
            && let Some(file) = file.as_mut()
        {
            let _ = writeln!(file, "{line}");
        }
    }
}

/// Runs the preload of `folder` with `program` and shows its window until it ends or the
/// player chooses. Without a window (none could be made) it runs to its end as before.
pub(crate) fn run(program: &Path, folder: &Path) -> Outcome {
    *PROGRESS.lock().unwrap_or_else(|e| e.into_inner()) = Progress::with_start(Instant::now());
    ENDED.store(false, Ordering::Relaxed);
    SAVED.store(false, Ordering::Relaxed);
    CHOICE.store(0, Ordering::Relaxed);
    HOVER.store(0, Ordering::Relaxed);
    *CONTROL.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let controls = preload_gate::enabled();
    LOAD.store(preload_gate::start_percent(), Ordering::Relaxed);
    PAUSED.store(false, Ordering::Relaxed);
    // Its own log, for a player to attach; the start's log is the title's.
    let log = log_path();
    *LOG_PATH.lock().unwrap_or_else(|e| e.into_inner()) =
        log.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
    let mut command = Command::new(program);
    // `--all`, or `--used` with VICTORY_PRELOAD_EARLY_FIRST=1 (`preload_scope`).
    command
        .arg("preload")
        .arg(folder)
        .arg(crate::preload_scope::current_argument())
        .env_remove("VICTORY_LOG_FILE");
    if let Some(log) = &log {
        command.env("VICTORY_LOG_FILE", log);
    }
    if controls {
        // The window's buttons write their lines here.
        command.stdin(Stdio::piped());
    }
    // stderr too: the log lines (`compile memory`, a save skipped) come there.
    let child = command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(e) => return Outcome::Finished(Err(e)),
    };
    *CONTROL.lock().unwrap_or_else(|e| e.into_inner()) = child.stdin.take();
    // The lines printed (not logged by the child) are added to the same file.
    let mut file = log
        .as_ref()
        .and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok());
    let reader = child.stdout.take().map(|out| {
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                println!("{line}");
                if let Some(file) = file.as_mut() {
                    let _ = writeln!(file, "{line}");
                }
                if saved_line(&line) {
                    SAVED.store(true, Ordering::Relaxed);
                }
                note(&line, &mut PROGRESS.lock().unwrap_or_else(|e| e.into_inner()));
            }
            ENDED.store(true, Ordering::Relaxed);
        })
    });
    // The stdout thread owns `file`; the stderr thread appends through its own handle.
    let err_file = log
        .as_ref()
        .and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok());
    let err_reader = child.stderr.take().map(|err| {
        std::thread::spawn(move || {
            read_stderr(err, err_file, |line| {
                eprintln!("{line}");
                note(line, &mut PROGRESS.lock().unwrap_or_else(|e| e.into_inner()));
            });
        })
    });
    window::show();
    // Close the control stdin pipe so the child's listener thread exits cleanly.
    *CONTROL.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *RESUME.lock().unwrap_or_else(|e| e.into_inner()) = String::new();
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
    if let Some(reader) = err_reader {
        let _ = reader.join();
    }
    if let Some(log) = &log {
        println!("Log: {}", log.display());
    }
    match choice {
        1 => Outcome::PlayNow,
        2 => Outcome::Quit,
        _ => Outcome::Finished(status),
    }
}

mod window {
    use super::{
        CHOICE, ENDED, HOVER, LOAD, Ordering, PAUSED, STEP_PILLS, activity_line, control, format_clock,
        play_hint, preload_gate, progress, telemetry,
    };
    use crate::preload_gate::Control;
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
    const SIZE: (i32, i32) = (660, 348);
    const MARGIN: i32 = 28;
    const FOOTER_Y: i32 = 286;

    /// Play now and Quit button rects at 96 DPI: `[left, top, right, bottom]`.
    const PLAY: [i32; 4] = [SIZE.0 - MARGIN - 148, 300, SIZE.0 - MARGIN, 334];
    const QUIT: [i32; 4] = [SIZE.0 - MARGIN - 148 - 10 - 92, 300, SIZE.0 - MARGIN - 148 - 10, 334];
    /// With the controls (`VICTORY_PRELOAD_CONTROLS=1`) the window is this much taller: a line
    /// with the load and a row of pill buttons above the footer.
    const CONTROLS_HEIGHT: i32 = 58;
    /// The load presets in percent, left to right (the last is "Max").
    const PRESETS: [usize; 4] = [10, 50, 80, 100];
    /// The pause/resume button, at the right of the preset row.
    const PAUSE: [i32; 4] = [SIZE.0 - MARGIN - 110, 310, SIZE.0 - MARGIN, 336];

    /// Preset `i`'s button at 96 DPI.
    fn preset(i: usize) -> [i32; 4] {
        let left = MARGIN + 66 * i as i32;
        [left, 310, left + 58, 336]
    }

    /// What is added to the window's height and to the footer's place.
    fn extra() -> i32 {
        if preload_gate::enabled() { CONTROLS_HEIGHT } else { 0 }
    }

    fn lowered(at: [i32; 4]) -> [i32; 4] {
        [at[0], at[1] + extra(), at[2], at[3] + extra()]
    }

    const DT_LEFT: u32 = 0x0;
    const DT_CENTER: u32 = 0x1;
    const DT_RIGHT: u32 = 0x2;
    const DT_VCENTER: u32 = 0x4;
    const DT_SINGLELINE: u32 = 0x20;
    const DT_NOPREFIX: u32 = 0x800;
    const DT_PATH_ELLIPSIS: u32 = 0x4000;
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

    /// The button at a point of the client area (pixels): 1 play now, 2 quit, 3 to 6 the load
    /// presets, 7 pause or resume, 0 none.
    fn button_at(hwnd: HWND, x: i32, y: i32) -> u8 {
        let dpi = window_dpi(hwnd);
        let inside = |r: RECT| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
        if inside(rect(lowered(PLAY), dpi)) {
            1
        } else if inside(rect(lowered(QUIT), dpi)) {
            2
        } else if extra() > 0 {
            if let Some(i) = (0..PRESETS.len()).find(|&i| inside(rect(preset(i), dpi))) {
                3 + i as u8
            } else if inside(rect(PAUSE, dpi)) {
                7
            } else {
                0
            }
        } else {
            0
        }
    }

    /// A load preset or pause pill button: filled with accent when active, outlined otherwise.
    ///
    /// # Safety
    /// `dc` is a valid device context.
    unsafe fn pill_button(dc: HDC, at: [i32; 4], label: &str, on: bool, hot: bool, dpi: i32) {
        let r = rect(at, dpi);
        let (bg, border, fg) = if on {
            let c = if hot { ACCENT_BRIGHT } else { ACCENT };
            (c, c, TEXT_ON_ACCENT)
        } else {
            let bg = if hot { BG_HOVER } else { BG_ELEVATED };
            let border = if hot { TEXT_SECONDARY } else { BORDER };
            (bg, border, TEXT_SECONDARY)
        };
        // SAFETY: caller guarantees `dc` is a valid device context.
        unsafe {
            round_box(dc, &r, bg, border, scaled(6, dpi));
            text(
                dc,
                "Segoe UI Semibold",
                label,
                at,
                12,
                if on { 600 } else { 500 },
                fg,
                DT_CENTER | DT_VCENTER,
                dpi,
            );
        }
    }

    /// A load preset or the pause button was pressed.
    fn pressed_control(button: u8) {
        match button {
            3..=6 => control(Control::Limit(PRESETS[button as usize - 3])),
            _ if PAUSED.load(Ordering::Relaxed) => control(Control::Go),
            _ => control(Control::Pause),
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
        let activity = activity_line(&p, now).unwrap_or_default();
        let saves_on_the_way = crate::warm::save_every_from(
            std::env::var("VICTORY_PRELOAD_SAVE_EVERY").ok().as_deref(),
        )
        .is_some();
        let hint = play_hint(&p, saves_on_the_way);
        let log = super::LOG_PATH.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let resume = super::RESUME.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut step_line = t.step_title;
        if let Some(began) = p.step_since
            && p.step > 0
        {
            step_line = format!("{step_line}  ({} in this step)", format_clock(now.duration_since(began).as_secs_f64()));
        }
        if !resume.is_empty() {
            step_line = format!("{step_line}  ·  {resume}");
        }
        let hover = HOVER.load(Ordering::Relaxed);
        let right = SIZE.0 - MARGIN;
        let inner_w = right - MARGIN;
        let add = extra();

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
                &step_line,
                [MARGIN, 94, right, 116],
                14,
                400,
                TEXT_SECONDARY,
                DT_LEFT | DT_END_ELLIPSIS,
                dpi,
            );

            // Progress bar track + active fill + subtle highlight strip
            let bar = rect([MARGIN, 122, right, 136], dpi);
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
            let card = rect([MARGIN, 148, right, 210], dpi);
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
                            top: scaled(158, dpi),
                            right: div_x + 1,
                            bottom: scaled(200, dpi),
                        },
                        BORDER,
                    );
                }
                text(dc, "Segoe UI Semibold", label, [x0 + 12, 157, x1 - 8, 173], 10, 600, TEXT_MUTED, DT_LEFT, dpi);
                text(dc, "Consolas", val, [x0 + 12, 177, x1 - 8, 199], 13, 600, *val_col, DT_LEFT | DT_END_ELLIPSIS, dpi);
            }

            // Activity line (what step 3 is doing / still-working notice)
            if !activity.is_empty() {
                text(
                    dc,
                    "Segoe UI",
                    &activity,
                    [MARGIN, 216, right, 234],
                    12,
                    400,
                    TEXT_SECONDARY,
                    DT_LEFT | DT_END_ELLIPSIS,
                    dpi,
                );
            }

            // Helper description above footer
            text(
                dc,
                "Segoe UI",
                hint,
                [MARGIN, 238, right, 256],
                12,
                400,
                TEXT_MUTED,
                DT_LEFT | DT_END_ELLIPSIS,
                dpi,
            );

            // Preload log path
            if !log.is_empty() {
                let shown = format!("Log: {log}");
                text(
                    dc,
                    "Segoe UI",
                    &shown,
                    [MARGIN, 260, right, 278],
                    11,
                    400,
                    TEXT_MUTED,
                    DT_LEFT | DT_PATH_ELLIPSIS,
                    dpi,
                );
            }

            // Live CPU-load presets and pause/resume controls (`VICTORY_PRELOAD_CONTROLS=1`)
            if add > 0 {
                let (load, paused) = (LOAD.load(Ordering::Relaxed), PAUSED.load(Ordering::Relaxed));
                let now_text = if paused {
                    format!("Paused (no new work starts; what has begun finishes). Limit when it goes on: {load} %.")
                } else if load >= 100 {
                    "Using all the threads the preload may use.".to_owned()
                } else {
                    format!("Using up to {load} % of the preload's threads.")
                };
                text(
                    dc,
                    "Segoe UI",
                    &now_text,
                    [MARGIN, 286, right, 304],
                    12,
                    400,
                    TEXT_SECONDARY,
                    DT_LEFT | DT_END_ELLIPSIS,
                    dpi,
                );
                for (i, preset_pct) in PRESETS.iter().enumerate() {
                    let label = if *preset_pct >= 100 { "Max".to_owned() } else { format!("{preset_pct}%") };
                    pill_button(dc, preset(i), &label, load == *preset_pct, hover as usize == 3 + i, dpi);
                }
                let pause_label = if paused { "Resume" } else { "Pause" };
                pill_button(dc, PAUSE, pause_label, paused, hover == 7, dpi);
            }

            // Elevated footer bar with hairline top border
            let footer_y = FOOTER_Y + add;
            fill(dc, &RECT { left: 0, top: scaled(footer_y, dpi), right: client.right, bottom: client.bottom }, BG_ELEVATED);
            fill(
                dc,
                &RECT {
                    left: 0,
                    top: scaled(footer_y, dpi),
                    right: client.right,
                    bottom: scaled(footer_y, dpi) + 1,
                },
                BORDER,
            );

            // Left footer hint
            let (play_at, quit_at) = (lowered(PLAY), lowered(QUIT));
            text(dc, "Segoe UI", "VIctory-MA Shader Preload", [MARGIN, 306 + add, quit_at[0] - 12, 328 + add], 12, 400, TEXT_MUTED, DT_LEFT, dpi);

            // Quit button (outlined secondary)
            let quit = rect(quit_at, dpi);
            let quit_bg = if hover == 2 { BG_HOVER } else { BG_CANVAS };
            let quit_border = if hover == 2 { TEXT_SECONDARY } else { BORDER };
            round_box(dc, &quit, quit_bg, quit_border, scaled(6, dpi));
            text(dc, "Segoe UI Semibold", "Quit", quit_at, 13, 600, TEXT_SECONDARY, DT_CENTER | DT_VCENTER, dpi);

            // Play now button (electric blue primary)
            let play = rect(play_at, dpi);
            let play_bg = if hover == 1 { ACCENT_BRIGHT } else { ACCENT };
            round_box(dc, &play, play_bg, play_bg, scaled(6, dpi));
            text(dc, "Segoe UI Semibold", "Play now", play_at, 13, 600, TEXT_ON_ACCENT, DT_CENTER | DT_VCENTER, dpi);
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
                    if pressed >= 3 {
                        // A load preset or pause: the window stays.
                        pressed_control(pressed);
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    } else if pressed != 0 {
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
            let mut r = RECT {
                left: 0,
                top: 0,
                right: scaled(SIZE.0, dpi),
                bottom: scaled(SIZE.1 + extra(), dpi),
            };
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

    #[test]
    fn the_childs_plain_error_lines_reach_the_log_once_and_its_logged_lines_do_not_repeat() {
        let path = std::env::temp_dir().join(format!("victory-preload-ui-test-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "2026-12-04T10:00:00.000000Z  INFO victory: hello\n").unwrap();
        let file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        let err = "2026-12-04T10:00:00.000000Z  INFO victory: hello\n\
                   \x1b[2m2026-12-04T10:00:01Z\x1b[0m  WARN x: y\n\
                   Error: creating C:/cache/shaders\n\
                   \n\
                   Caused by:\n    \
                   Cannot create a file when that file already exists. (os error 183)\n";
        let mut echoed = 0;
        read_stderr(err.as_bytes(), Some(file), |_| echoed += 1);
        assert_eq!(echoed, 6);
        let log = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(log.matches("Error: creating C:/cache/shaders").count(), 1);
        assert_eq!(log.matches("(os error 183)").count(), 1);
        assert_eq!(log.matches("Caused by:").count(), 1);
        assert_eq!(log.matches("INFO victory: hello").count(), 1);
        assert_eq!(log.matches("WARN x: y").count(), 0);
    }

    #[test]
    fn only_the_librarys_last_line_says_it_was_saved() {
        assert!(saved_line("5595 of 5595 in the pipeline library in 212 s"));
        assert!(!saved_line("1000 of 5595 in the library, 12 s"));
        assert!(!saved_line("3000 of 62500, 95 s"));
        assert!(!saved_line("into the pipeline library: 5595 pipelines (loading and slow ones), 8 threads"));
    }

    #[test]
    fn what_the_last_line_said_is_the_activity() {
        let known = "into the pipeline library: 822 pipelines (loading and slow ones), 8 threads";
        let p = after(&[known]);
        assert_eq!((p.step, p.activity), (3, Activity::Building));
        let p = after(&[known, "opening the pipeline library"]);
        assert_eq!(p.activity, Activity::Opening);
        // the first count means it is making them
        let p = after(&[known, "opening the pipeline library", "5 of 822 in the library, 3 s"]);
        assert_eq!((p.done, p.activity), (5, Activity::Building));
        let p = after(&[known, "822 of 822 in the library, 90 s", "saving the pipeline library"]);
        assert_eq!(p.activity, Activity::Saving);
        // the library's own warning, from stderr
        let warn = "2026-12-04T10:00:00Z  WARN victory_gpu::pipeline::library: host pipeline library not saved this time: could not acquire the writer lock";
        let p = after(&[known, warn]);
        assert_eq!(p.activity, Activity::LockHeld);
        // the end line is still step 3
        let p = after(&[known, "822 of 822 in the pipeline library in 95 s"]);
        assert_eq!((p.step, p.done, p.total), (3, 822, 822));
        // an opening line first (the preload can say it before the count line): step 3
        let p = after(&["opening the pipeline library"]);
        assert_eq!((p.step, p.activity), (3, Activity::Opening));
    }

    #[test]
    fn a_count_standing_still_is_said_to_be_work_only_while_compiles_go_on() {
        let now = Instant::now();
        let ago = |s: u64| now.checked_sub(Duration::from_secs(s));
        let mut p = Progress {
            step: 3,
            done: 3,
            total: 822,
            changed: ago(90),
            activity: Activity::Building,
            ..Progress::empty()
        };
        assert_eq!(activity_line(&p, now).unwrap(), "Making pipelines. A slow one can take seconds.");
        note("2026-12-04T10:00:00Z  INFO victory_gpu::compilemem: compile memory: process 900 MB private", &mut p);
        assert!(p.compiling);
        assert_eq!(
            activity_line(&p, now).unwrap(),
            "Still working: no new count for 90 s. Large pipelines take a while."
        );
        // under a minute: the plain line
        p.changed = ago(59);
        assert_eq!(activity_line(&p, now).unwrap(), "Making pipelines. A slow one can take seconds.");
        assert_eq!(activity_line(&Progress::empty(), now), None);
    }

    #[test]
    fn the_play_now_hint_is_true_for_step_three() {
        let p = Progress { step: 3, ..Progress::empty() };
        assert!(play_hint(&p, false).contains("Step 3 is kept only when it finishes"));
        assert!(!play_hint(&p, true).contains("Step 3 is kept only when it finishes"));
        assert!(!play_hint(&Progress { step: 2, ..Progress::empty() }, false).contains("Step 3 is kept only when it finishes"));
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
            step_since: Some(started),
            changed: Some(now),
            activity: Activity::Building,
            rate_ema: Some(160.0),
            last_sample: Some((now, 21000)),
            ..Progress::empty()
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
