//! Pure-Rust Discord Local IPC client.
//!
//! Automatically scans standard Discord, Canary, PTB, Vesktop, Equibop,
//! Legcord, WebCord, Flatpak, and Snap socket paths so every Discord-compatible
//! client works simultaneously without external crates.

use crate::{DEFAULT_LARGE_IMAGE, DOWNLOAD_URL, RpcConfig, RpcSnapshot};
use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
const OP_CLOSE: u32 = 2;

const IPC_READ_TIMEOUT: Duration = Duration::from_millis(1500);
const IPC_WRITE_TIMEOUT: Duration = Duration::from_millis(1000);
const IPC_CLOSE_TIMEOUT: Duration = Duration::from_millis(150);

#[cfg(target_os = "windows")]
const PIPE_NOWAIT: u32 = 0x0000_0001;

#[cfg(target_os = "windows")]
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

pub struct DiscordIpc {
    #[cfg(target_os = "windows")]
    pipe: std::fs::File,
    #[cfg(unix)]
    pipe: std::os::unix::net::UnixStream,
    nonce: u64,
}

pub fn candidate_ipc_paths() -> Vec<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        (0..10)
            .map(|i| PathBuf::from(format!(r"\\.\pipe\discord-ipc-{i}")))
            .collect()
    }
    #[cfg(unix)]
    {
        let mut dirs = Vec::new();
        for key in ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"] {
            if let Some(val) = std::env::var_os(key).filter(|v| !v.is_empty()) {
                let base = PathBuf::from(val);
                dirs.push(base.clone());
                // Flatpak / Snap Discord & alternative clients (Vesktop, Equibop, WebCord)
                for sub in [
                    "app/com.discordapp.Discord",
                    "app/dev.vencord.Vesktop",
                    "app/org.equicord.equibop",
                    "app/io.github.spacingbat3.webcord",
                    "snap.discord",
                    "snap.discord-canary",
                ] {
                    dirs.push(base.join(sub));
                }
            }
        }
        dirs.push(PathBuf::from("/tmp"));
        let mut out = Vec::new();
        for d in dirs {
            for i in 0..10 {
                out.push(d.join(format!("discord-ipc-{i}")));
            }
        }
        out
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        Vec::new()
    }
}

pub fn any_ipc_available() -> bool {
    for path in candidate_ipc_paths() {
        #[cfg(target_os = "windows")]
        {
            if std::fs::OpenOptions::new().read(true).write(true).open(&path).is_ok() {
                return true;
            }
        }
        #[cfg(unix)]
        {
            if std::os::unix::net::UnixStream::connect(&path).is_ok() {
                return true;
            }
        }
    }
    false
}

impl DiscordIpc {
    pub fn connect(app_id: &str) -> io::Result<Self> {
        let mut last_err = io::Error::new(io::ErrorKind::NotFound, "no Discord IPC pipe found");
        for path in candidate_ipc_paths() {
            #[cfg(target_os = "windows")]
            let opened = std::fs::OpenOptions::new().read(true).write(true).open(&path);
            #[cfg(unix)]
            let opened = std::os::unix::net::UnixStream::connect(&path);

            match opened {
                Ok(pipe) => {
                    #[cfg(target_os = "windows")]
                    {
                        use std::os::windows::io::AsRawHandle;
                        let mode = PIPE_NOWAIT;
                        // SAFETY: valid opened named pipe handle; `mode` outlives call.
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
                    let mut client = Self { pipe, nonce: 1 };
                    let hs = json!({ "v": 1, "client_id": app_id });
                    client.write_packet(OP_HANDSHAKE, &hs, IPC_WRITE_TIMEOUT)?;
                    // Consume READY frame (bounded wait so a stalled client never hangs).
                    let _ = client.read_packet(IPC_READ_TIMEOUT);
                    return Ok(client);
                }
                Err(err) => last_err = err,
            }
        }
        Err(last_err)
    }

    pub fn set_activity(&mut self, activity: &Value) -> io::Result<()> {
        let pid = std::process::id();
        let nonce = self.nonce.to_string();
        self.nonce += 1;
        let payload = json!({
            "cmd": "SET_ACTIVITY",
            "args": {
                "pid": pid,
                "activity": activity
            },
            "nonce": nonce
        });
        self.write_packet(OP_FRAME, &payload, IPC_WRITE_TIMEOUT)?;
        let _ = self.read_packet(IPC_READ_TIMEOUT);
        Ok(())
    }

    fn write_packet(&mut self, op: u32, payload: &Value, timeout: Duration) -> io::Result<()> {
        let bytes = serde_json::to_vec(payload)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let frame = encode_frame(op, &bytes);
        self.write_all_timeout(&frame, timeout)?;
        self.pipe.flush()
    }

    fn read_packet(&mut self, timeout: Duration) -> io::Result<(u32, Vec<u8>)> {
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
        #[cfg(target_os = "windows")]
        {
            let deadline = Instant::now() + timeout;
            while !buf.is_empty() {
                match self.pipe.write(buf) {
                    Ok(0) => {
                        if Instant::now() >= deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "Discord IPC pipe write timed out",
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Ok(n) => buf = &buf[n..],
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "Discord IPC pipe write timed out",
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = timeout;
            self.pipe.write_all(buf)
        }
    }

    fn read_exact_timeout(&mut self, mut buf: &mut [u8], deadline: Instant) -> io::Result<()> {
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::io::AsRawHandle;
            while !buf.is_empty() {
                let mut avail: u32 = 0;
                // SAFETY: valid named pipe handle; output pointer valid for call.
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
                            "Discord IPC pipe read timed out",
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(10));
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
                                "Discord IPC pipe read timed out",
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = deadline;
            self.pipe.read_exact(buf)
        }
    }
}

impl Drop for DiscordIpc {
    fn drop(&mut self) {
        let _ = self.write_packet(OP_CLOSE, &json!({}), IPC_CLOSE_TIMEOUT);
    }
}

pub fn encode_frame(op: u32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(&op.to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// Sanitizes Discord text fields to valid 2..=128 character strings.
pub fn sanitize_text(input: &str) -> String {
    let t = input.trim();
    if t.is_empty() {
        return "VIctory-MA".into();
    }
    if t.chars().count() == 1 {
        return format!("{t} ");
    }
    t.chars().take(128).collect()
}

pub fn build_activity(snap: &RpcSnapshot, cfg: &RpcConfig) -> Value {
    let mut act = serde_json::Map::new();
    let details = if cfg.show_gpu && !snap.gpu.is_empty() {
        sanitize_text(&format!("{} · {}", snap.details, snap.gpu))
    } else {
        sanitize_text(&snap.details)
    };
    act.insert("details".into(), Value::String(details));
    act.insert("state".into(), Value::String(sanitize_text(&snap.state)));

    if cfg.show_elapsed {
        act.insert("timestamps".into(), json!({ "start": snap.started_unix }));
    }

    let large_img = {
        let trimmed = cfg.large_image.trim();
        if trimmed.is_empty() || trimmed == "logo" {
            DEFAULT_LARGE_IMAGE
        } else {
            trimmed
        }
    };
    let large_text = if snap.preset.trim().is_empty() {
        sanitize_text(&format!("Grand Theft Auto VI · VIctory-MA · {}", snap.console))
    } else {
        sanitize_text(&format!(
            "Grand Theft Auto VI · VIctory-MA · {} ({})",
            snap.console, snap.preset
        ))
    };

    let mut assets = serde_json::Map::new();
    assets.insert("large_image".into(), Value::String(large_img.into()));
    assets.insert("large_text".into(), Value::String(large_text));
    act.insert("assets".into(), Value::Object(assets));

    if cfg.show_buttons {
        act.insert(
            "buttons".into(),
            json!([
                { "label": "Download VIctory-MA", "url": DOWNLOAD_URL }
            ]),
        );
    }

    Value::Object(act)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_little_endian_discord_frame() {
        let frame = encode_frame(OP_HANDSHAKE, b"{}");
        assert_eq!(&frame[0..4], &0u32.to_le_bytes());
        assert_eq!(&frame[4..8], &2u32.to_le_bytes());
        assert_eq!(&frame[8..], b"{}");
    }

    #[test]
    fn sanitize_pads_single_char_and_caps_len() {
        assert_eq!(sanitize_text("V"), "V ");
        assert_eq!(sanitize_text(&"x".repeat(200)).len(), 128);
    }

    #[test]
    fn activity_respects_gpu_description_and_github_button_flags() {
        let snap = RpcSnapshot {
            details: "Playing GTA 6 with VIctory-MA".into(),
            gpu: "RTX 4070".into(),
            ..Default::default()
        };

        let mut cfg = RpcConfig {
            show_gpu: true,
            show_buttons: true,
            ..Default::default()
        };
        let act = build_activity(&snap, &cfg);
        assert!(act["details"].as_str().unwrap().contains("RTX 4070"));
        assert!(!act["assets"]["large_text"].as_str().unwrap().contains("RTX 4070"));
        assert_eq!(act["assets"]["large_image"].as_str(), Some(DEFAULT_LARGE_IMAGE));
        assert_eq!(act["buttons"][0]["label"].as_str(), Some("Download VIctory-MA"));
        assert_eq!(act["buttons"][0]["url"].as_str(), Some(DOWNLOAD_URL));

        cfg.show_gpu = false;
        cfg.show_buttons = false;
        let act_off = build_activity(&snap, &cfg);
        assert!(!act_off["details"].as_str().unwrap().contains("RTX 4070"));
        assert!(act_off.get("buttons").is_none());
    }
}
