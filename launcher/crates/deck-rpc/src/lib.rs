//! Multi-app Rich Presence & live status broadcast for VIctory-MA Deck.
//!
//! 1. **Discord IPC** (pure Rust, zero external crate): works with Discord
//!    Stable/Canary/PTB, Vesktop, Equibop, Legcord, WebCord, OpenAsar, and arRPC
//!    on Windows (`\\.\pipe\discord-ipc-0..9`) and Linux (XDG, TMPDIR, Flatpak, Snap).
//! 2. **Atomic `status.json`**: consumed by OBS Studio, Waybar, Polybar,
//!    Rainmeter, Stream Deck, AutoHotkey, and custom scripts.
//! 3. **Loopback-only HTTP/SSE server (`127.0.0.1:<port>`)**: read-only `/status`,
//!    `/events` (Server-Sent Events), and `/logo.svg` for overlays and tools.
//!
//! Privacy rule: never sends filesystem paths, game folder paths, or usernames.

pub mod discord;
pub mod local_api;

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_LOCAL_PORT: u16 = 17421;
pub const REPO_URL: &str = "https://github.com/MahanYTT/VIctory-MA";
pub const DOWNLOAD_URL: &str = "https://github.com/MahanYTT/VIctory-MA/releases/latest";
/// Discord's official `Grand Theft Auto VI` application ID (snowflake).
pub const DEFAULT_DISCORD_APP_ID: &str = "1445160676522856458";
/// Official Grand Theft Auto VI logo hosted on Discord's app-icons CDN.
pub const DEFAULT_LARGE_IMAGE: &str =
    "https://cdn.discordapp.com/app-icons/1445160676522856458/251322eb2a778edc62ecce8d791e3701.png?size=512";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RpcConfig {
    pub discord_enabled: bool,
    /// Optional Discord Developer Portal Application ID (17-20 digit snowflake).
    /// Also read from `VICTORY_DISCORD_APP_ID` env var when blank.
    pub discord_app_id: String,
    pub local_enabled: bool,
    pub local_port: u16,
    pub show_gpu: bool,
    pub show_buttons: bool,
    pub show_elapsed: bool,
    pub large_image: String,
}

impl Default for RpcConfig {
    fn default() -> Self {
        Self {
            discord_enabled: true,
            discord_app_id: String::new(),
            local_enabled: true,
            local_port: DEFAULT_LOCAL_PORT,
            show_gpu: true,
            show_buttons: true,
            show_elapsed: true,
            large_image: DEFAULT_LARGE_IMAGE.into(),
        }
    }
}

impl RpcConfig {
    pub fn effective_app_id(&self) -> Option<String> {
        let env = std::env::var("VICTORY_DISCORD_APP_ID").ok();
        let raw = env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.discord_app_id.trim());
        if raw.is_empty() {
            return Some(DEFAULT_DISCORD_APP_ID.to_string());
        }
        if raw.len() >= 17 && raw.len() <= 21 && raw.bytes().all(|b| b.is_ascii_digit()) {
            Some(raw.to_string())
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RpcSnapshot {
    pub app: String,
    pub version: String,
    pub state: String,
    pub details: String,
    pub playing: bool,
    pub tab: String,
    pub preset: String,
    pub console: String,
    pub resolution: String,
    pub upscaler: String,
    pub frame_gen: u8,
    pub gpu: String,
    pub fps_low: u32,
    pub fps_high: u32,
    pub vram_used_mb: i64,
    pub vram_budget_mb: i64,
    pub download_pct: Option<u8>,
    pub started_unix: u64,
    pub updated_unix: u64,
    pub discord_connected: bool,
    pub discord_status: String,
}

impl Default for RpcSnapshot {
    fn default() -> Self {
        let now = unix_now();
        Self {
            app: "VIctory-MA Deck".into(),
            version: "0.1.0".into(),
            state: "Ready to play".into(),
            details: "VIctory-MA Deck".into(),
            playing: false,
            tab: "PLAY".into(),
            preset: "GOOD".into(),
            console: "Series S".into(),
            resolution: "1080p".into(),
            upscaler: "DLSS".into(),
            frame_gen: 2,
            gpu: String::new(),
            fps_low: 0,
            fps_high: 0,
            vram_used_mb: 0,
            vram_budget_mb: 0,
            download_pct: None,
            started_unix: now,
            updated_unix: now,
            discord_connected: false,
            discord_status: "Idle".into(),
        }
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct RpcStatus {
    pub discord_connected: bool,
    pub discord_label: String,
    pub local_endpoint: Option<String>,
    pub status_file: PathBuf,
}

enum RpcCmd {
    Update(Box<RpcSnapshot>),
    Reconfigure(RpcConfig),
    Shutdown,
}

pub struct RpcService {
    tx: Sender<RpcCmd>,
    status: Arc<Mutex<RpcStatus>>,
    done: Arc<(Mutex<bool>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl RpcService {
    pub fn start(
        cfg: RpcConfig,
        status_file: PathBuf,
        logo_svg: &'static str,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<RpcCmd>();
        let shared = Arc::new(Mutex::new(RpcSnapshot::default()));
        let status = Arc::new(Mutex::new(RpcStatus {
            discord_connected: false,
            discord_label: "Waiting".into(),
            local_endpoint: None,
            status_file: status_file.clone(),
        }));
        let done = Arc::new((Mutex::new(false), Condvar::new()));

        let st_clone = Arc::clone(&status);
        let shared_clone = Arc::clone(&shared);
        let done_clone = Arc::clone(&done);
        let worker = thread::Builder::new()
            .name("victory-rpc".into())
            .spawn(move || {
                run_worker(rx, cfg, status_file, logo_svg, shared_clone, st_clone);
                let (lock, cvar) = &*done_clone;
                let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
                *finished = true;
                cvar.notify_all();
            })
            .ok();

        Self {
            tx,
            status,
            done,
            worker,
        }
    }

    pub fn publish(&self, snap: RpcSnapshot) {
        let _ = self.tx.send(RpcCmd::Update(Box::new(snap)));
    }

    pub fn reconfigure(&self, cfg: RpcConfig) {
        let _ = self.tx.send(RpcCmd::Reconfigure(cfg));
    }

    pub fn status(&self) -> RpcStatus {
        self.status
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| RpcStatus {
                discord_connected: false,
                discord_label: "Unavailable".into(),
                local_endpoint: None,
                status_file: PathBuf::new(),
            })
    }
}

impl Drop for RpcService {
    fn drop(&mut self) {
        let _ = self.tx.send(RpcCmd::Shutdown);
        if let Some(h) = self.worker.take() {
            let (lock, cvar) = &*self.done;
            let deadline = Instant::now() + Duration::from_millis(400);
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
                let _ = h.join();
            }
            // Otherwise detach so a stalled Discord named pipe cannot hang exit.
        }
    }
}

fn write_status_file(path: &PathBuf, snap: &RpcSnapshot) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(snap) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json.as_bytes()).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

fn run_worker(
    rx: Receiver<RpcCmd>,
    mut cfg: RpcConfig,
    status_file: PathBuf,
    logo_svg: &'static str,
    shared: Arc<Mutex<RpcSnapshot>>,
    status: Arc<Mutex<RpcStatus>>,
) {
    let mut http_server = if cfg.local_enabled {
        local_api::LocalServer::start(cfg.local_port, Arc::clone(&shared), logo_svg)
    } else {
        None
    };

    let mut discord_client: Option<discord::DiscordIpc> = None;
    let mut last_connect_try = Instant::now() - Duration::from_secs(30);
    let mut last_discord_sync = Instant::now() - Duration::from_secs(10);
    let mut last_file_write = Instant::now() - Duration::from_secs(10);
    let mut latest = RpcSnapshot::default();
    let mut dirty_discord = true;
    let mut dirty_local = true;

    let set_status = |connected: bool, label: &str, endpoint: Option<String>| {
        if let Ok(mut s) = status.lock() {
            s.discord_connected = connected;
            s.discord_label = label.to_string();
            s.local_endpoint = endpoint;
        }
    };

    loop {
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(RpcCmd::Update(snap)) => {
                let snap = *snap;
                let changed = snap.state != latest.state
                    || snap.details != latest.details
                    || snap.playing != latest.playing
                    || snap.download_pct != latest.download_pct
                    || snap.preset != latest.preset
                    || snap.console != latest.console
                    || snap.resolution != latest.resolution
                    || snap.gpu != latest.gpu;
                latest = snap;
                if changed {
                    dirty_discord = true;
                    dirty_local = true;
                }
            }
            Ok(RpcCmd::Reconfigure(new_cfg)) => {
                let restart_http = new_cfg.local_enabled != cfg.local_enabled
                    || new_cfg.local_port != cfg.local_port;
                let reset_discord = new_cfg.discord_enabled != cfg.discord_enabled
                    || new_cfg.discord_app_id != cfg.discord_app_id;
                cfg = new_cfg;
                if reset_discord {
                    discord_client = None;
                    last_connect_try = Instant::now() - Duration::from_secs(30);
                }
                if restart_http {
                    http_server = if cfg.local_enabled {
                        local_api::LocalServer::start(cfg.local_port, Arc::clone(&shared), logo_svg)
                    } else {
                        None
                    };
                }
                dirty_discord = true;
                dirty_local = true;
            }
            Ok(RpcCmd::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                drop(discord_client);
                drop(http_server);
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }

        // Manage Discord IPC lifecycle (auto-reconnect every 15s, no crash when closed).
        // While the child `victory.exe` game process is running, yield Discord IPC
        // ownership to it so both processes never fight over the same activity slot.
        let endpoint = http_server.as_ref().map(|s| s.endpoint.clone());
        if !cfg.discord_enabled {
            discord_client = None;
            latest.discord_connected = false;
            latest.discord_status = "Disabled".into();
            set_status(false, "Disabled", endpoint.clone());
        } else if latest.playing {
            discord_client = None;
            last_connect_try = Instant::now() - Duration::from_secs(30);
            latest.discord_connected = true;
            latest.discord_status = "In-game (victory.exe)".into();
            set_status(true, "In-game (victory.exe)", endpoint.clone());
        } else if let Some(app_id) = cfg.effective_app_id() {
            if discord_client.is_none() && last_connect_try.elapsed() >= Duration::from_secs(15) {
                last_connect_try = Instant::now();
                match discord::DiscordIpc::connect(&app_id) {
                    Ok(client) => {
                        discord_client = Some(client);
                        dirty_discord = true;
                        latest.discord_connected = true;
                        latest.discord_status = "Connected".into();
                    }
                    Err(_) => {
                        latest.discord_connected = false;
                        latest.discord_status = "Discord not open".into();
                    }
                }
            }
            if let Some(ref mut client) = discord_client
                && dirty_discord
                && last_discord_sync.elapsed() >= Duration::from_secs(4)
            {
                let activity = discord::build_activity(&latest, &cfg);
                if client.set_activity(&activity).is_ok() {
                    dirty_discord = false;
                    last_discord_sync = Instant::now();
                    latest.discord_connected = true;
                    latest.discord_status = "Connected".into();
                } else {
                    discord_client = None;
                    latest.discord_connected = false;
                    latest.discord_status = "Reconnecting".into();
                }
            }
            let lbl = if discord_client.is_some() {
                "Connected"
            } else {
                &latest.discord_status
            };
            set_status(discord_client.is_some(), lbl, endpoint.clone());
        } else {
            discord_client = None;
            let pipe_open = discord::any_ipc_available();
            latest.discord_connected = false;
            latest.discord_status = if pipe_open {
                "Add Discord App ID".into()
            } else {
                "No App ID".into()
            };
            set_status(false, &latest.discord_status, endpoint.clone());
        }

        // Update shared snapshot, status.json, and SSE listeners on change (or 30s heartbeat).
        if dirty_local || last_file_write.elapsed() >= Duration::from_secs(30) {
            latest.updated_unix = unix_now();
            if let Ok(mut guard) = shared.lock() {
                *guard = latest.clone();
            }
            if cfg.local_enabled {
                write_status_file(&status_file, &latest);
            }
            dirty_local = false;
            last_file_write = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_discord_app_ids() {
        let mut cfg = RpcConfig::default();
        assert_eq!(cfg.effective_app_id().as_deref(), Some(DEFAULT_DISCORD_APP_ID));
        cfg.discord_app_id = "abc".into();
        assert!(cfg.effective_app_id().is_none());
        cfg.discord_app_id = "123456789012345678".into();
        assert_eq!(cfg.effective_app_id().as_deref(), Some("123456789012345678"));
    }
}
