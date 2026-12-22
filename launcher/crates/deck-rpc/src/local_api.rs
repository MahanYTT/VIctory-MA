//! Loopback-only read-only HTTP + SSE status API (`127.0.0.1:<port>`).
//!
//! Lets OBS Studio browser sources, Stream Deck plugins, Waybar, Polybar,
//! Rainmeter, Touch Portal, and custom dashboards subscribe to live VIctory-MA
//! Deck status with zero external dependencies and zero filesystem exposure.

use crate::RpcSnapshot;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub struct LocalServer {
    pub endpoint: String,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LocalServer {
    pub fn start(
        port: u16,
        shared: Arc<Mutex<RpcSnapshot>>,
        logo_svg: &'static str,
    ) -> Option<Self> {
        let addr = format!("127.0.0.1:{port}");
        let listener = TcpListener::bind(&addr).ok()?;
        let _ = listener.set_nonblocking(true);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let endpoint = format!("http://{addr}/status");

        let handle = thread::Builder::new()
            .name("victory-rpc-http".into())
            .spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let snap = Arc::clone(&shared);
                            let sf = Arc::clone(&stop_flag);
                            let _ = thread::Builder::new()
                                .name("victory-rpc-conn".into())
                                .spawn(move || handle_conn(stream, snap, logo_svg, sf));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(80));
                        }
                        Err(_) => break,
                    }
                }
            })
            .ok()?;

        Some(Self {
            endpoint,
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for LocalServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_conn(
    mut stream: TcpStream,
    shared: Arc<Mutex<RpcSnapshot>>,
    logo_svg: &'static str,
    stop: Arc<AtomicBool>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let mut buf = [0u8; 2048];
    let Ok(n) = stream.read(&mut buf) else {
        return;
    };
    if n == 0 {
        return;
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let first_line = req.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/");

    if method != "GET" && method != "HEAD" {
        let _ = write_http(&mut stream, "405 Method Not Allowed", "text/plain", b"GET only");
        return;
    }

    match path {
        "/" | "/status" | "/v1/status" => {
            let body = shared
                .lock()
                .ok()
                .and_then(|s| serde_json::to_vec(&*s).ok())
                .unwrap_or_else(|| b"{}".to_vec());
            let _ = write_http(&mut stream, "200 OK", "application/json; charset=utf-8", &body);
        }
        "/logo.svg" => {
            let _ = write_http(&mut stream, "200 OK", "image/svg+xml", logo_svg.as_bytes());
        }
        "/events" => {
            let hdr = "HTTP/1.1 200 OK\r\n\
Content-Type: text/event-stream\r\n\
Cache-Control: no-cache\r\n\
Connection: keep-alive\r\n\
Access-Control-Allow-Origin: *\r\n\r\n";
            if stream.write_all(hdr.as_bytes()).is_err() {
                return;
            }
            let mut last_json = String::new();
            while !stop.load(Ordering::Relaxed) {
                let json = shared
                    .lock()
                    .ok()
                    .and_then(|s| serde_json::to_string(&*s).ok())
                    .unwrap_or_default();
                if json != last_json {
                    let msg = format!("data: {json}\n\n");
                    if stream.write_all(msg.as_bytes()).is_err() || stream.flush().is_err() {
                        break;
                    }
                    last_json = json;
                }
                thread::sleep(Duration::from_millis(500));
            }
        }
        _ => {
            let _ = write_http(&mut stream, "404 Not Found", "text/plain", b"not found");
        }
    }
}

fn write_http(stream: &mut TcpStream, status: &str, ctype: &str, body: &[u8]) -> std::io::Result<()> {
    let hdr = format!(
        "HTTP/1.1 {status}\r\n\
Content-Type: {ctype}\r\n\
Content-Length: {}\r\n\
Cache-Control: no-cache\r\n\
Access-Control-Allow-Origin: *\r\n\
Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(hdr.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}
