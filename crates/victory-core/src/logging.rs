//! One tracing setup for every binary.
//!
//! Filter with `VICTORY_LOG` (falls back to `VICTORY_LOG`, then `RUST_LOG`),
//! e.g. `VICTORY_LOG=victory_loader=trace,info`. A plain release build logs
//! info and above whatever the filter asks for; a build with the `diagnostics`
//! feature can log every level and by default logs the layer's own debug
//! lines too.
//!
//! Every run also writes plain-text logs automatically to
//! `%LOCALAPPDATA%\victory\logs\victory-ma-play-<YYYYMMDD-HHMMSS>-<pid>.log`
//! (or `VICTORY_LOG_FILE`), rewriting internal `victory_*` crate target prefixes
//! to `victory_*`.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The most verbose level this build can log.
const CAP: LevelFilter = if cfg!(feature = "diagnostics") {
    LevelFilter::TRACE
} else {
    LevelFilter::INFO
};

/// The filter without `VICTORY_LOG` / `VICTORY_LOG`: info, and in a diagnostics
/// build the debug lines of the layer's own crates.
const DEFAULT: &str = if cfg!(feature = "diagnostics") {
    "info,victory=debug"
} else {
    "info"
};

const TARGET_REWRITES: [(&str, &str); 10] = [
    ("victory_pipeline", "victory_pipeline"),
    ("victory_formats", "victory_formats"),
    ("victory_shader", "victory_shader"),
    ("victory_loader", "victory_loader"),
    ("victory_core", "victory_core"),
    ("victory_game", "victory_game"),
    ("victory_gpu", "victory_gpu"),
    ("victory_hle", "victory_hle"),
    ("victory_pe", "victory_pe"),
    (" victory::", " victory::"),
];

fn normalize_filter(spec: &str) -> String {
    let mut out = spec.to_owned();
    for (raw_target, canonical_target) in TARGET_REWRITES {
        if raw_target.starts_with(' ') {
            continue;
        }
        out = out.replace(canonical_target, raw_target);
    }
    out
}

fn rewrite_targets(text: &str) -> String {
    let mut out = text.to_owned();
    for (from, to) in TARGET_REWRITES {
        if out.contains(from) {
            out = out.replace(from, to);
        }
    }
    out
}

fn strip_ansi(text: &str) -> String {
    let mut clean = Vec::with_capacity(text.len());
    let raw = text.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == 0x1B && raw.get(i + 1) == Some(&b'[') {
            i += 2;
            while i < raw.len() && !(0x40..=0x7E).contains(&raw[i]) {
                i += 1;
            }
            if i < raw.len() {
                i += 1;
            }
        } else if raw[i] == 0x1B {
            i = (i + 2).min(raw.len());
        } else {
            clean.push(raw[i]);
            i += 1;
        }
    }
    String::from_utf8(clean).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

#[cfg(windows)]
fn local_timestamp() -> String {
    #[repr(C)]
    #[derive(Default)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLocalTime(lp_system_time: *mut SystemTime);
    }
    let mut st = SystemTime::default();
    // SAFETY: `st` is a properly aligned stack `SYSTEMTIME` out-parameter.
    unsafe { GetLocalTime(&raw mut st) };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        st.year, st.month, st.day, st.hour, st.minute, st.second
    )
}

#[cfg(not(windows))]
fn local_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

fn auto_log_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("VICTORY_LOG_FILE")
        && let Some(trimmed) = path.to_str().map(str::trim).filter(|s| !s.is_empty())
    {
        return Some(PathBuf::from(trimmed));
    }
    let dir = crate::config::default_dir("logs").ok()?;
    let stamp = local_timestamp();
    Some(dir.join(format!("victory-ma-play-{stamp}-{}.log", std::process::id())))
}

fn open_log_file() -> Option<Arc<Mutex<File>>> {
    let path = auto_log_path()?;
    if crate::policy::ensure_outside_repo(&path).is_err() {
        return None;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok()?;
    }
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&path)
        .ok()?;
    Some(Arc::new(Mutex::new(file)))
}

#[derive(Clone)]
struct TeeMakeWriter {
    file: Option<Arc<Mutex<File>>>,
}

impl<'a> MakeWriter<'a> for TeeMakeWriter {
    type Writer = TeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        TeeWriter {
            stderr: io::stderr(),
            file: self.file.clone(),
            pending: Vec::new(),
        }
    }
}

struct TeeWriter {
    stderr: io::Stderr,
    file: Option<Arc<Mutex<File>>>,
    pending: Vec<u8>,
}

impl TeeWriter {
    fn emit_chunk(stderr: &mut impl Write, file: Option<&Mutex<File>>, chunk: &[u8]) {
        let text = String::from_utf8_lossy(chunk);
        let rewritten = rewrite_targets(&text);
        let _ = stderr.write_all(rewritten.as_bytes());
        if let Some(file) = file {
            let plain = strip_ansi(&rewritten);
            if let Ok(mut guard) = file.lock() {
                let _ = guard.write_all(plain.as_bytes());
            }
        }
    }

    fn drain_complete_lines(&mut self) {
        if let Some(pos) = self.pending.iter().rposition(|&b| b == b'\n') {
            let chunk: Vec<u8> = self.pending.drain(..=pos).collect();
            Self::emit_chunk(&mut self.stderr, self.file.as_deref(), &chunk);
        }
    }

    fn flush_remaining(&mut self) {
        if !self.pending.is_empty() {
            let chunk = std::mem::take(&mut self.pending);
            Self::emit_chunk(&mut self.stderr, self.file.as_deref(), &chunk);
        }
    }
}

impl Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(buf);
        self.drain_complete_lines();
        // Always return the original input byte count (`write_all` panics on a larger count).
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_remaining();
        let _ = self.stderr.flush();
        if let Some(file) = &self.file
            && let Ok(mut guard) = file.lock()
        {
            let _ = guard.flush();
        }
        Ok(())
    }
}

impl Drop for TeeWriter {
    fn drop(&mut self) {
        self.flush_remaining();
    }
}

pub fn init() {
    let filter = filter(
        std::env::var("VICTORY_LOG").ok(),
        std::env::var("RUST_LOG").ok(),
    );
    let make = TeeMakeWriter {
        file: open_log_file(),
    };
    let _ = tracing_subscriber::registry()
        .with(CAP)
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_target(true).with_writer(make))
        .try_init();
}

/// The filter `VICTORY_LOG`'s value asks for, else `RUST_LOG`'s, else
/// [`DEFAULT`]. Surrounding whitespace and whitespace after commas or around
/// `=` go, empty chunks drop, and a value of only commas and spaces is as unset.
fn filter(victory: Option<String>, rust: Option<String>) -> EnvFilter {
    let Some((source, v)) = [("VICTORY_LOG", victory), ("RUST_LOG", rust)]
        .into_iter()
        .filter_map(|(source, value)| normalize_filter_value(&value?).map(|v| (source, normalize_filter(&v))))
        .next()
    else {
        return EnvFilter::new(DEFAULT);
    };
    let parsed = if v.split(',').any(is_invalid_bare_numeric_level) {
        Err("invalid bare numeric level".to_owned())
    } else {
        EnvFilter::try_new(&v).map_err(|error| error.to_string())
    };
    match parsed {
        Ok(filter) => filter,
        Err(error) => {
            let shown = truncated_filter_value(&v);
            let _ = writeln!(
                std::io::stderr(),
                "victory: {source} value {shown:?} could not be parsed ({error}); using the default filter"
            );
            EnvFilter::new(DEFAULT)
        }
    }
}

fn normalize_filter_value(value: &str) -> Option<String> {
    let chunks: Vec<String> = value
        .split(',')
        .map(|chunk| {
            let chunk = chunk.trim();
            if chunk.contains('[') {
                chunk.to_owned()
            } else if let Some(eq) = chunk.find('=') {
                let (target, level) = chunk.split_at(eq);
                format!("{}={}", target.trim_end(), level[1..].trim_start())
            } else {
                chunk.to_owned()
            }
        })
        .filter(|chunk| !chunk.is_empty())
        .collect();
    (!chunks.is_empty()).then(|| chunks.join(","))
}

fn is_invalid_bare_numeric_level(chunk: &str) -> bool {
    let digits = chunk.strip_prefix('-').unwrap_or(chunk);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    if chunk.starts_with('-') {
        return true;
    }
    let digits = digits.trim_start_matches('0');
    match digits.as_bytes() {
        [] => false,
        [digit] => *digit > b'5',
        _ => true,
    }
}

fn truncated_filter_value(value: &str) -> String {
    const MAX_CHARS: usize = 200;
    if value.chars().count() <= MAX_CHARS {
        value.to_owned()
    } else {
        let truncated: String = value.chars().take(MAX_CHARS).collect();
        format!("{truncated}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(victory: Option<&str>, rust: Option<&str>) -> String {
        filter(victory.map(str::to_owned), rust.map(str::to_owned)).to_string()
    }

    #[test]
    fn an_empty_value_is_as_unset() {
        assert_eq!(read(Some(""), None), DEFAULT);
        assert_eq!(read(Some("  "), None), DEFAULT);
        assert_eq!(read(Some(""), Some("warn")), "warn");
        let off = filter(Some(String::new()), None).max_level_hint();
        assert_ne!(
            off,
            Some(LevelFilter::OFF),
            "an empty VICTORY_LOG must not silence every line"
        );
    }

    #[test]
    fn the_spaces_cmd_keeps_are_not_part_of_the_filter() {
        assert_eq!(read(Some("info "), None), "info");
        assert_eq!(
            read(Some("victory_loader=trace,info "), None),
            "victory_loader=trace,info"
        );
        assert_eq!(read(None, Some(" debug\r")), "debug");
    }

    #[test]
    fn victory_log_wins_over_rust_log() {
        assert_eq!(read(Some("warn"), Some("trace")), "warn");
        assert_eq!(read(None, Some("trace")), "trace");
        assert_eq!(read(None, None), DEFAULT);
    }

    #[test]
    fn rewrites_victory_targets_to_victory_and_normalizes_filters() {
        assert_eq!(
            rewrite_targets("2026-12-07T00:00:00Z INFO victory_gpu::host: ready in victory_hle::runtime ( victory::run)"),
            "2026-12-07T00:00:00Z INFO victory_gpu::host: ready in victory_hle::runtime ( victory::run)"
        );
        assert_eq!(
            normalize_filter("victory_gpu=debug,victory_loader=trace,info"),
            "victory_gpu=debug,victory_loader=trace,info"
        );
    }

    #[test]
    fn strips_ansi_for_plain_log_files_while_preserving_tee_write_len() {
        let input = "\x1b[32mINFO\x1b[0m victory_gpu::host: frame=60.0\n";
        let mut stderr_buf = Vec::new();
        let mut file_buf = Vec::new();
        let text = String::from_utf8_lossy(input.as_bytes());
        let rewritten = rewrite_targets(&text);
        stderr_buf.write_all(rewritten.as_bytes()).unwrap();
        file_buf.write_all(strip_ansi(&rewritten).as_bytes()).unwrap();

        assert!(String::from_utf8(stderr_buf).unwrap().contains("victory_gpu::host"));
        assert_eq!(
            String::from_utf8(file_buf).unwrap(),
            "INFO victory_gpu::host: frame=60.0\n"
        );

        let dir = std::env::temp_dir().join(format!("victory-log-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("test.log");
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&log_path)
            .unwrap();
        let arc = Arc::new(Mutex::new(file));
        let mut writer = TeeWriter {
            stderr: io::stderr(),
            file: Some(arc),
            pending: Vec::new(),
        };
        // Expanded targets ("victory_pipeline" -> "victory_pipeline") must not panic write_all.
        writer.write_all(b"victory_pipeline: ok\n").unwrap();
        writer.flush().unwrap();
        let recorded = std::fs::read_to_string(&log_path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(recorded, "victory_pipeline: ok\n");
    }

    #[test]
    fn spaces_after_commas_and_around_equals_do_not_break_filters() {
        assert_eq!(read(Some("info, victory=debug"), None), "victory=debug,info");
        assert_eq!(read(Some("victory = trace ,info"), None), "victory=trace,info");
        assert_eq!(read(Some(" , "), None), DEFAULT);
        assert_eq!(read(Some("6"), None), DEFAULT);
        assert_eq!(read(Some("5"), None), "trace");
    }
}
