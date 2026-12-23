//! Loopback-only read-only HTTP + SSE status API (`127.0.0.1:<port>`).
//!
//! Lets OBS Studio browser sources, Stream Deck plugins, Waybar, Polybar,
//! Rainmeter, Touch Portal, and custom dashboards subscribe to live VIctory-MA
//! Deck status with zero external dependencies and zero filesystem exposure.

use crate::RpcSnapshot;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MAX_SSE_CLIENTS: usize = 8;

struct SseSlot {
    counter: Arc<AtomicUsize>,
}

impl SseSlot {
    fn try_acquire(counter: Arc<AtomicUsize>) -> Option<Self> {
        let mut cur = counter.load(Ordering::Relaxed);
        loop {
            if cur >= MAX_SSE_CLIENTS {
                return None;
            }
            match counter.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self { counter }),
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for SseSlot {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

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
        let sse_clients = Arc::new(AtomicUsize::new(0));
        let endpoint = format!("http://{addr}/status");

        let handle = thread::Builder::new()
            .name("victory-rpc-http".into())
            .spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let snap = Arc::clone(&shared);
                            let sf = Arc::clone(&stop_flag);
                            let sse = Arc::clone(&sse_clients);
                            let _ = thread::Builder::new()
                                .name("victory-rpc-conn".into())
                                .spawn(move || handle_conn(stream, snap, logo_svg, sf, sse));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(250));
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
    sse_clients: Arc<AtomicUsize>,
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
        let _ = write_http(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain",
            b"GET only",
            true,
        );
        return;
    }
    let send_body = method != "HEAD";

    match path {
        "/" | "/status" | "/v1/status" => {
            let body = shared
                .lock()
                .ok()
                .and_then(|s| serde_json::to_vec(&*s).ok())
                .unwrap_or_else(|| b"{}".to_vec());
            let _ = write_http(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                &body,
                send_body,
            );
        }
        "/logo.svg" => {
            let _ = write_http(
                &mut stream,
                "200 OK",
                "image/svg+xml",
                logo_svg.as_bytes(),
                send_body,
            );
        }
        "/events" => {
            if !send_body {
                let hdr = "HTTP/1.1 200 OK\r\n\
Content-Type: text/event-stream\r\n\
Cache-Control: no-cache\r\n\
Connection: close\r\n\
Access-Control-Allow-Origin: *\r\n\r\n";
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.flush();
                return;
            }
            let Some(_slot) = SseSlot::try_acquire(sse_clients) else {
                let _ = write_http(
                    &mut stream,
                    "503 Service Unavailable",
                    "text/plain",
                    b"too many SSE clients",
                    true,
                );
                return;
            };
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
            let _ = write_http(
                &mut stream,
                "404 Not Found",
                "text/plain",
                b"not found",
                send_body,
            );
        }
    }
}

fn write_http(
    stream: &mut TcpStream,
    status: &str,
    ctype: &str,
    body: &[u8],
    send_body: bool,
) -> std::io::Result<()> {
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
    if send_body {
        stream.write_all(body)?;
    }
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_slot_caps_at_eight_and_releases_on_drop() {
        let count = Arc::new(AtomicUsize::new(0));
        let mut slots = Vec::new();
        for _ in 0..MAX_SSE_CLIENTS {
            slots.push(SseSlot::try_acquire(Arc::clone(&count)).expect("slot"));
        }
        assert!(SseSlot::try_acquire(Arc::clone(&count)).is_none());
        slots.pop();
        assert!(SseSlot::try_acquire(Arc::clone(&count)).is_some());
    }

    #[test]
    fn head_request_omits_body_and_keeps_content_length() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let shared = Arc::new(Mutex::new(RpcSnapshot::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let sse = Arc::new(AtomicUsize::new(0));
        let t = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            handle_conn(s, shared, "<svg/>", stop, sse);
        });

        let mut client = TcpStream::connect(addr).unwrap();
        client.write_all(b"HEAD /logo.svg HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        let mut out = String::new();
        client.read_to_string(&mut out).unwrap();
        t.join().unwrap();

        let (hdr, body) = out.split_once("\r\n\r\n").unwrap();
        assert!(hdr.contains("Content-Length: 6"));
        assert!(body.is_empty());
    }
}
