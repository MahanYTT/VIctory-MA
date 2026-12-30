//! Built-in Discord Rich Presence (`VICTORY_DISCORD_RPC`, default on) for
//! `victory.exe` gameplay sessions.
//!
//! Connects directly over Discord's local IPC named pipe (`\\.\pipe\discord-ipc-0..9`
//! on Windows) with zero external crates, compatible with Discord Stable, PTB,
//! Canary, Vesktop, Equibop, Legcord, WebCord, OpenAsar, and arRPC.
//!
//! Uses Discord's official `Grand Theft Auto VI` application ID
//! (`1445160676522856458`) and its official GTA VI icon hosted on Discord's CDN
//! so presence works out of the box with zero user setup:
//!
//! - Title: **Grand Theft Auto VI**
//! - Details: **Playing GTA 6 with VIctory-MA**
//! - State: active profile, resolution, upscaler, and frame generation
//! - Large Image: official GTA VI logo (`cdn.discordapp.com`)
//! - Button: **Download VIctory-MA** (`https://github.com/MahanYTT/VIctory-MA/releases/latest`)
//!
//! Runs on a low-overhead background thread (`victory-discord-rpc`) with bounded
//! non-blocking pipe I/O so a missing or stalled Discord client never delays game
//! startup or exit. Set `VICTORY_DISCORD_RPC=0` to disable,
//! `VICTORY_DISCORD_BUTTONS=0` to hide the download button, or
//! `VICTORY_DISCORD_APP_ID=<snowflake>` to override the application ID.

use std::io::{self, Read, Write};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Discord's official `Grand Theft Auto VI` application ID (snowflake).
pub const DEFAULT_APP_ID: &str = "1445160676522856458";

/// Official Grand Theft Auto VI logo hosted on Discord's app-icons CDN.
pub const DEFAULT_LARGE_IMAGE: &str =
    "https://cdn.discordapp.com/app-icons/1445160676522856458/251322eb2a778edc62ecce8d791e3701.png?size=512";

pub const DEFAULT_DETAILS: &str = "Playing GTA 6 with VIctory-MA";
pub const DEFAULT_LARGE_TEXT: &str = "Grand Theft Auto VI · VIctory-MA";
pub const DOWNLOAD_LABEL: &str = "Download VIctory-MA";
pub const DOWNLOAD_URL: &str = "https://github.com/MahanYTT/VIctory-MA/releases/latest";

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
const OP_CLOSE: u32 = 2;

const IPC_READ_TIMEOUT: Duration = Duration::from_millis(1200);
const IPC_WRITE_TIMEOUT: Duration = Duration::from_millis(800);
const IPC_CLOSE_TIMEOUT: Duration = Duration::from_millis(150);
const RECONNECT_INTERVAL: Duration = Duration::from_secs(15);
const SHUTDOWN_WAIT: Duration = Duration::from_millis(300);

#[cfg(windows)]
const PIPE_NOWAIT: u32 = 0x0000_0001;

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetNamedPipeHandleState(
        h_named_pipe: *mut std::ffi::c_void,
        lp_mode: *const u32,
        lp_max_collection_count: *const u32,
        lp_collect_data_timeout: *const u32,
    ) -> i32;
    fn PeekNamedPipe(
        h_named_pipe: *mut std::ffi::c_void,
        lp_buffer: *mut std::ffi::c_void,
        n_buffer_size: u32,
        lp_bytes_read: *mut u32,
        lp_total_bytes_avail: *mut u32,
        lp_bytes_left_this_message: *mut u32,
    ) -> i32;
}

/// RAII guard for the background Discord Rich Presence worker.
/// Dropping it signals clean disconnect (`OP_CLOSE`) with a bounded wait.
pub struct DiscordRpcGuard {
    stop_tx: Option<Sender<()>>,
    done: Option<Arc<(Mutex<bool>, Condvar)>>,
    worker: Option<JoinHandle<()>>,
}

impl DiscordRpcGuard {
    fn disabled() -> Self {
        Self {
            stop_tx: None,
            done: None,
            worker: None,
        }
    }
}

impl Drop for DiscordRpcGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let (Some(done), Some(handle)) = (self.done.take(), self.worker.take()) {
            let (lock, cvar) = &*done;
            let deadline = Instant::now() + SHUTDOWN_WAIT;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*finished {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (next, res) = cvar
                    .wait_timeout(finished, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                finished = next;
                if res.timed_out() {
                    break;
                }
            }
            if *finished {
                let _ = handle.join();
            }
            // Otherwise detach so a stalled Discord named pipe cannot hang game exit.
        }
    }
}

fn parse_enabled(raw: Option<&str>) -> bool {
    let Some(val) = raw.map(str::trim) else {
        return true;
    };
    if val.is_empty() {
        return true;
    }
    !(val == "0"
        || val.eq_ignore_ascii_case("off")
        || val.eq_ignore_ascii_case("false")
        || val.eq_ignore_ascii_case("no"))
}

fn resolve_app_id(raw: Option<&str>) -> String {
    if let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty())
        && (17..=21).contains(&val.len())
        && val.bytes().all(|b| b.is_ascii_digit())
    {
        return val.to_owned();
    }
    DEFAULT_APP_ID.to_owned()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PresenceSpec {
    app_id: String,
    details: String,
    state: String,
    started_unix: u64,
    large_image: String,
    large_text: String,
    show_button: bool,
}

fn format_resolution_label(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    match s.to_ascii_lowercase().as_str() {
        "4k" | "2160p" | "3840x2160" => Some("4K".into()),
        "1440p" | "2560x1440" => Some("1440p".into()),
        "1080p" | "1920x1080" => Some("1080p".into()),
        "936p" | "1664x936" => Some("936p".into()),
        "720p" | "1280x720" => Some("720p".into()),
        _ if s.contains('x') || s.contains('X') => Some(s.to_ascii_lowercase()),
        _ => Some(s.to_owned()),
    }
}

fn format_upscaler_label(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "dlss" | "1" => Some("DLSS"),
        "fsr" | "fsr3" | "fsr4" | "2" => Some("FSR"),
        "xess" => Some("XeSS"),
        "dittosr" | "3" => Some("DittoSR"),
        _ => None,
    }
}

#[derive(Default)]
struct StateInputs<'a> {
    console_name: &'a str,
    console_preset: Option<&'a str>,
    resolution: Option<&'a str>,
    upscaler: Option<&'a str>,
    fg_mult: Option<&'a str>,
    dlss_fg: Option<&'a str>,
    fsr_fg: Option<&'a str>,
    xess_fg: Option<&'a str>,
}

fn build_state_line(i: &StateInputs<'_>) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(4);
    let profile = match i
        .console_preset
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("ps5_pro" | "ps5-pro" | "ps5pro") => "PS5 Pro",
        _ => i.console_name.trim(),
    };
    if !profile.is_empty() {
        parts.push(profile.to_owned());
    }
    if let Some(res) = i.resolution.and_then(format_resolution_label) {
        parts.push(res);
    }
    if let Some(up) = i.upscaler.and_then(format_upscaler_label) {
        parts.push(up.to_owned());
    }
    let mult = i
        .fg_mult
        .and_then(|v| v.trim().parse::<u8>().ok())
        .filter(|&m| (2..=6).contains(&m));
    let any_fg = i
        .dlss_fg
        .is_some_and(|v| matches!(v.trim(), "1" | "2" | "3" | "4" | "on" | "true"))
        || i.fsr_fg
            .is_some_and(|v| matches!(v.trim(), "1" | "on" | "true"))
        || i.xess_fg
            .is_some_and(|v| matches!(v.trim(), "1" | "2" | "3" | "4" | "on" | "true"));
    if let Some(m) = mult {
        parts.push(format!("{m}x FG"));
    } else if any_fg {
        parts.push("Frame Gen".into());
    }
    if parts.len() <= 1 {
        parts.push("Native PC".into());
    }
    parts.join(" · ")
}

fn current_presence_spec() -> PresenceSpec {
    let console_name = victory_hle::console::current().name();
    let env_get = |k: &str| std::env::var(k).ok();
    let preset = env_get("VICTORY_CONSOLE_PRESET");
    let res = env_get("VICTORY_RESOLUTION").or_else(|| env_get("VICTORY_NATIVE_SIZE"));
    let upscaler = env_get("VICTORY_UPSCALER");
    let fg_mult = env_get("VICTORY_FG_MULT").or_else(|| env_get("VICTORY_DLSS_FG_MULT"));
    let dlss_fg = env_get("VICTORY_DLSS_FG");
    let fsr_fg = env_get("VICTORY_FSR_FG");
    let xess_fg = env_get("VICTORY_XESS_FG");
    let state = build_state_line(&StateInputs {
        console_name,
        console_preset: preset.as_deref(),
        resolution: res.as_deref(),
        upscaler: upscaler.as_deref(),
        fg_mult: fg_mult.as_deref(),
        dlss_fg: dlss_fg.as_deref(),
        fsr_fg: fsr_fg.as_deref(),
        xess_fg: xess_fg.as_deref(),
    });
    PresenceSpec {
        app_id: resolve_app_id(env_get("VICTORY_DISCORD_APP_ID").as_deref()),
        details: DEFAULT_DETAILS.to_owned(),
        state,
        started_unix: unix_now(),
        large_image: DEFAULT_LARGE_IMAGE.to_owned(),
        large_text: DEFAULT_LARGE_TEXT.to_owned(),
        show_button: parse_enabled(env_get("VICTORY_DISCORD_BUTTONS").as_deref()),
    }
}

/// Starts the background Discord Rich Presence worker for the active gameplay
/// session unless `VICTORY_DISCORD_RPC=0`.
pub fn start_for_title() -> DiscordRpcGuard {
    if !parse_enabled(std::env::var("VICTORY_DISCORD_RPC").ok().as_deref()) {
        tracing::debug!("discord rpc: disabled by VICTORY_DISCORD_RPC=0");
        return DiscordRpcGuard::disabled();
    }
    let spec = current_presence_spec();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let done_bg = Arc::clone(&done);
    let worker = thread::Builder::new()
        .name("victory-discord-rpc".into())
        .spawn(move || {
            run_worker(spec, stop_rx);
            let (lock, cvar) = &*done_bg;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            *finished = true;
            cvar.notify_all();
        })
        .ok();
    DiscordRpcGuard {
        stop_tx: Some(stop_tx),
        done: Some(done),
        worker,
    }
}

fn run_worker(spec: PresenceSpec, stop_rx: Receiver<()>) {
    let mut client: Option<DiscordIpc> = None;
    let mut last_try = Instant::now() - RECONNECT_INTERVAL;
    let mut last_heartbeat = Instant::now();
    let mut logged_connected = false;

    loop {
        if client.is_none() && last_try.elapsed() >= RECONNECT_INTERVAL {
            last_try = Instant::now();
            if let Ok(mut ipc) = DiscordIpc::connect(&spec.app_id) {
                if ipc.set_activity(&spec).is_ok() {
                    if !logged_connected {
                        logged_connected = true;
                        tracing::info!(
                            app_id = %spec.app_id,
                            state = %spec.state,
                            "discord rpc: Rich Presence active"
                        );
                    }
                    client = Some(ipc);
                    last_heartbeat = Instant::now();
                }
            }
        } else if let Some(ref mut ipc) = client
            && last_heartbeat.elapsed() >= Duration::from_secs(60)
        {
            // Keep presence refreshed in case Discord silently restarted its pipe.
            if ipc.set_activity(&spec).is_err() {
                client = None;
                last_try = Instant::now() - RECONNECT_INTERVAL;
            } else {
                last_heartbeat = Instant::now();
            }
        }

        match stop_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                drop(client);
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = std::fmt::Write::write_fmt(&mut out, format_args!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

fn sanitize_text(input: &str) -> String {
    let t = input.trim();
    if t.is_empty() {
        return "VIctory-MA".into();
    }
    if t.chars().count() == 1 {
        return format!("{t} ");
    }
    t.chars().take(128).collect()
}

fn handshake_json(app_id: &str) -> String {
    format!(r#"{{"v":1,"client_id":"{}"}}"#, json_escape(app_id))
}

fn set_activity_json(pid: u32, nonce: u64, spec: &PresenceSpec) -> String {
    let details = json_escape(&sanitize_text(&spec.details));
    let state = json_escape(&sanitize_text(&spec.state));
    let large_image = json_escape(spec.large_image.trim());
    let large_text = json_escape(&sanitize_text(&spec.large_text));
    let buttons = if spec.show_button {
        format!(
            r#","buttons":[{{"label":"{}","url":"{}"}}]"#,
            json_escape(DOWNLOAD_LABEL),
            json_escape(DOWNLOAD_URL),
        )
    } else {
        String::new()
    };
    format!(
        r#"{{"cmd":"SET_ACTIVITY","args":{{"pid":{pid},"activity":{{"details":"{details}","state":"{state}","timestamps":{{"start":{start}}},"assets":{{"large_image":"{large_image}","large_text":"{large_text}"}}{buttons}}}}},"nonce":"{nonce}"}}"#,
        start = spec.started_unix,
    )
}

fn encode_frame(op: u32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(&op.to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    out
}

struct DiscordIpc {
    #[cfg(windows)]
    pipe: std::fs::File,
    #[cfg(unix)]
    pipe: std::os::unix::net::UnixStream,
    nonce: u64,
}

impl DiscordIpc {
    fn connect(app_id: &str) -> io::Result<Self> {
        let mut last_err = io::Error::new(io::ErrorKind::NotFound, "no Discord IPC pipe found");
        for i in 0..10u32 {
            #[cfg(windows)]
            let opened = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(format!(r"\\.\pipe\discord-ipc-{i}"));
            #[cfg(unix)]
            let opened = {
                let dir = std::env::var_os("XDG_RUNTIME_DIR")
                    .or_else(|| std::env::var_os("TMPDIR"))
                    .unwrap_or_else(|| std::ffi::OsString::from("/tmp"));
                std::os::unix::net::UnixStream::connect(
                    std::path::PathBuf::from(dir).join(format!("discord-ipc-{i}")),
                )
            };
            match opened {
                Ok(pipe) => {
                    #[cfg(windows)]
                    {
                        use std::os::windows::io::AsRawHandle;
                        let mode = PIPE_NOWAIT;
                        // SAFETY: `pipe` is a valid opened named pipe handle and `mode` lives for the call.
                        unsafe {
                            let _ = SetNamedPipeHandleState(
                                pipe.as_raw_handle(),
                                &mode,
                                std::ptr::null(),
                                std::ptr::null(),
                            );
                        }
                    }
                    #[cfg(unix)]
                    {
                        let _ = pipe.set_read_timeout(Some(IPC_READ_TIMEOUT));
                        let _ = pipe.set_write_timeout(Some(IPC_WRITE_TIMEOUT));
                    }
                    let mut ipc = Self { pipe, nonce: 1 };
                    let hs = handshake_json(app_id);
                    ipc.write_frame(OP_HANDSHAKE, hs.as_bytes(), IPC_WRITE_TIMEOUT)?;
                    let _ = ipc.read_frame(IPC_READ_TIMEOUT)?;
                    return Ok(ipc);
                }
                Err(err) => last_err = err,
            }
        }
        Err(last_err)
    }

    fn set_activity(&mut self, spec: &PresenceSpec) -> io::Result<()> {
        let nonce = self.nonce;
        self.nonce = self.nonce.wrapping_add(1);
        let payload = set_activity_json(std::process::id(), nonce, spec);
        self.write_frame(OP_FRAME, payload.as_bytes(), IPC_WRITE_TIMEOUT)?;
        let _ = self.read_frame(IPC_READ_TIMEOUT);
        Ok(())
    }

    fn write_frame(&mut self, op: u32, body: &[u8], timeout: Duration) -> io::Result<()> {
        let frame = encode_frame(op, body);
        self.write_all_timeout(&frame, timeout)?;
        self.pipe.flush()
    }

    fn read_frame(&mut self, timeout: Duration) -> io::Result<(u32, Vec<u8>)> {
        let deadline = Instant::now() + timeout;
        let mut hdr = [0u8; 8];
        self.read_exact_timeout(&mut hdr, deadline)?;
        let op = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        if len > 1024 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "IPC frame too large"));
        }
        let mut body = vec![0u8; len];
        self.read_exact_timeout(&mut body, deadline)?;
        Ok((op, body))
    }

    fn write_all_timeout(&mut self, mut buf: &[u8], timeout: Duration) -> io::Result<()> {
        #[cfg(windows)]
        {
            let deadline = Instant::now() + timeout;
            while !buf.is_empty() {
                match self.pipe.write(buf) {
                    Ok(0) => {
                        if Instant::now() >= deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "Discord IPC write timed out",
                            ));
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    Ok(n) => buf = &buf[n..],
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "Discord IPC write timed out",
                            ));
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = timeout;
            self.pipe.write_all(buf)
        }
    }

    fn read_exact_timeout(&mut self, mut buf: &mut [u8], deadline: Instant) -> io::Result<()> {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            while !buf.is_empty() {
                let mut avail: u32 = 0;
                // SAFETY: `self.pipe` is a valid opened named pipe handle and `&mut avail` is writable.
                let ok = unsafe {
                    PeekNamedPipe(
                        self.pipe.as_raw_handle(),
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        &mut avail,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                if avail == 0 {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "Discord IPC read timed out",
                        ));
                    }
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                let to_read = buf.len().min(avail as usize);
                match self.pipe.read(&mut buf[..to_read]) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "Discord IPC pipe closed",
                        ));
                    }
                    Ok(n) => buf = &mut buf[n..],
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "Discord IPC read timed out",
                            ));
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = deadline;
            self.pipe.read_exact(buf)
        }
    }
}

impl Drop for DiscordIpc {
    fn drop(&mut self) {
        let _ = self.write_frame(OP_CLOSE, b"{}", IPC_CLOSE_TIMEOUT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_little_endian_ipc_frame() {
        let frame = encode_frame(OP_HANDSHAKE, b"{}");
        assert_eq!(&frame[0..4], &0u32.to_le_bytes());
        assert_eq!(&frame[4..8], &2u32.to_le_bytes());
        assert_eq!(&frame[8..], b"{}");
    }

    #[test]
    fn resolves_default_gta6_app_id_and_accepts_valid_override() {
        assert_eq!(resolve_app_id(None), DEFAULT_APP_ID);
        assert_eq!(resolve_app_id(Some("")), DEFAULT_APP_ID);
        assert_eq!(resolve_app_id(Some("not-an-id")), DEFAULT_APP_ID);
        assert_eq!(
            resolve_app_id(Some("123456789012345678")),
            "123456789012345678"
        );
    }

    #[test]
    fn env_toggle_defaults_on_and_honors_off_values() {
        assert!(parse_enabled(None));
        assert!(parse_enabled(Some("")));
        assert!(parse_enabled(Some("1")));
        assert!(!parse_enabled(Some("0")));
        assert!(!parse_enabled(Some("0 ")));
        assert!(!parse_enabled(Some("off")));
        assert!(!parse_enabled(Some("FALSE")));
    }

    #[test]
    fn builds_clean_state_line_from_runtime_switches() {
        assert_eq!(
            build_state_line(&StateInputs {
                console_name: "Xbox Series X",
                resolution: Some("2560x1440"),
                upscaler: Some("dlss"),
                fg_mult: Some("3"),
                dlss_fg: Some("1"),
                ..Default::default()
            }),
            "Xbox Series X · 1440p · DLSS · 3x FG"
        );
        assert_eq!(
            build_state_line(&StateInputs {
                console_name: "Xbox Series X",
                console_preset: Some("ps5_pro"),
                resolution: Some("4k"),
                upscaler: Some("fsr"),
                fsr_fg: Some("1"),
                ..Default::default()
            }),
            "PS5 Pro · 4K · FSR · Frame Gen"
        );
        assert_eq!(
            build_state_line(&StateInputs {
                console_name: "Xbox Series S",
                ..Default::default()
            }),
            "Xbox Series S · Native PC"
        );
    }

    #[test]
    fn activity_json_contains_gta6_logo_details_and_download_button() {
        let spec = PresenceSpec {
            app_id: DEFAULT_APP_ID.into(),
            details: DEFAULT_DETAILS.into(),
            state: "Xbox Series X · 1440p · DLSS".into(),
            started_unix: 1_700_000_000,
            large_image: DEFAULT_LARGE_IMAGE.into(),
            large_text: DEFAULT_LARGE_TEXT.into(),
            show_button: true,
        };
        let payload = set_activity_json(42, 7, &spec);
        assert!(payload.contains(r#""cmd":"SET_ACTIVITY""#));
        assert!(payload.contains(r#""details":"Playing GTA 6 with VIctory-MA""#));
        assert!(payload.contains(DEFAULT_LARGE_IMAGE));
        assert!(payload.contains(r#""label":"Download VIctory-MA""#));
        assert!(payload.contains(DOWNLOAD_URL));

        let no_btn = set_activity_json(
            42,
            8,
            &PresenceSpec {
                show_button: false,
                ..spec
            },
        );
        assert!(!no_btn.contains(r#""buttons""#));
    }
}
