//! Pure-Rust Discord Local IPC client.
//!
//! Automatically scans standard Discord, Canary, PTB, Vesktop, Equibop,
//! Legcord, WebCord, Flatpak, and Snap socket paths so every Discord-compatible
//! client works simultaneously without external crates.

use crate::{REPO_URL, RpcConfig, RpcSnapshot};
use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::path::PathBuf;

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
const OP_CLOSE: u32 = 2;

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
                    let mut client = Self { pipe, nonce: 1 };
                    let hs = json!({ "v": 1, "client_id": app_id });
                    client.write_packet(OP_HANDSHAKE, &hs)?;
                    // Consume READY frame (wait briefly on Unix).
                    let _ = client.read_packet();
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
        self.write_packet(OP_FRAME, &payload)?;
        let _ = self.read_packet();
        Ok(())
    }

    fn write_packet(&mut self, op: u32, payload: &Value) -> io::Result<()> {
        let bytes = serde_json::to_vec(payload)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let frame = encode_frame(op, &bytes);
        self.pipe.write_all(&frame)?;
        self.pipe.flush()
    }

    fn read_packet(&mut self) -> io::Result<(u32, Vec<u8>)> {
        let mut hdr = [0u8; 8];
        self.pipe.read_exact(&mut hdr)?;
        let op = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        if len > 1024 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "IPC frame too large"));
        }
        let mut body = vec![0u8; len];
        self.pipe.read_exact(&mut body)?;
        Ok((op, body))
    }
}

impl Drop for DiscordIpc {
    fn drop(&mut self) {
        let _ = self.write_packet(OP_CLOSE, &json!({}));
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

    let large_img = if cfg.large_image.trim().is_empty() {
        "logo"
    } else {
        cfg.large_image.trim()
    };
    let large_text = if cfg.show_gpu && !snap.gpu.is_empty() {
        sanitize_text(&format!("{} · {}", snap.gpu, snap.preset))
    } else {
        sanitize_text(&format!("VIctory-MA · {}", snap.console))
    };

    let mut assets = serde_json::Map::new();
    assets.insert("large_image".into(), Value::String(large_img.into()));
    assets.insert("large_text".into(), Value::String(large_text));
    act.insert("assets".into(), Value::Object(assets));

    if cfg.show_buttons {
        act.insert(
            "buttons".into(),
            json!([
                { "label": "Get VIctory-MA", "url": REPO_URL }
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
            details: "Playing VIctory-MA".into(),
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
        assert_eq!(act["buttons"][0]["url"].as_str(), Some(REPO_URL));

        cfg.show_gpu = false;
        cfg.show_buttons = false;
        let act_off = build_activity(&snap, &cfg);
        assert!(!act_off["details"].as_str().unwrap().contains("RTX 4070"));
        assert!(act_off.get("buttons").is_none());
    }
}
