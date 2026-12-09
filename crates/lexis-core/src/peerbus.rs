//! PeerBus: inter-bot coordination over a localhost HTTP bus, mirroring the
//! v1 contract kairos exposes (`kairos/src/kairosbot/core/peerbus.nim`).
//!
//! Every bot serves the same base API so the fleet can see each other:
//!   GET  /v1/info   -> {name, kind, version}
//!   GET  /v1/state  -> {busy, detail}
//!   POST /v1/events -> push events
//!
//! The point is that kairos and lexis share one local LLM: before inferring,
//! lexis waits (bounded) for a busy peer to free up, and marks itself busy
//! while it infers, so the two do not hammer the model at the same time.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;

fn d_enabled() -> bool {
    true
}
fn d_host() -> String {
    "127.0.0.1".into()
}
fn d_port() -> u16 {
    8311
}

/// `peerbus` section of config.json. `peers` maps peer name -> base URL.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerBusConfig {
    #[serde(default = "d_enabled")]
    pub enabled: bool,
    #[serde(default = "d_host")]
    pub host: String,
    #[serde(default = "d_port")]
    pub port: u16,
    #[serde(default)]
    pub peers: HashMap<String, String>,
}

impl Default for PeerBusConfig {
    fn default() -> Self {
        let mut peers = HashMap::new();
        // kairos hosts the bus on 8310 by default.
        peers.insert("kairos".into(), "http://127.0.0.1:8310".into());
        Self {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 8311,
            peers,
        }
    }
}

#[derive(Default)]
struct Busy {
    on: bool,
    detail: String,
}

#[derive(Clone)]
struct Inner {
    name: String,
    kind: String,
    version: String,
    busy: Arc<Mutex<Busy>>,
    peers: HashMap<String, String>,
}

/// Handle to the local bus. Cheap to clone.
#[derive(Clone)]
pub struct PeerBus {
    inner: Arc<Inner>,
}

impl PeerBus {
    /// Starts the localhost server (best-effort: a port clash only disables
    /// the server, never the bot) and returns the handle.
    pub fn start(cfg: &PeerBusConfig, name: &str, version: &str) -> Self {
        let inner = Arc::new(Inner {
            name: name.into(),
            kind: "bot".into(),
            version: version.into(),
            busy: Arc::new(Mutex::new(Busy::default())),
            peers: cfg.peers.clone(),
        });
        if cfg.enabled {
            let inner2 = Arc::clone(&inner);
            let host = cfg.host.clone();
            let port = cfg.port;
            std::thread::Builder::new()
                .name("peerbus".into())
                .spawn(move || serve(inner2, &host, port))
                .ok();
        }
        Self { inner }
    }

    fn set_busy(&self, on: bool, detail: &str) {
        if let Ok(mut b) = self.inner.busy.lock() {
            b.on = on;
            b.detail = if on {
                detail.to_string()
            } else {
                String::new()
            };
        }
    }

    /// Wait (bounded) for every peer to be free, then mark self busy. The
    /// returned guard clears the busy flag when dropped.
    pub async fn enter(&self, wait: Duration) -> Guard {
        for (_name, base) in &self.inner.peers {
            let _ = wait_peer_free(base, wait).await;
        }
        self.set_busy(true, "inferring");
        Guard { bus: self.clone() }
    }
}

/// Clears the busy flag on drop, so early returns cannot leave it stuck.
pub struct Guard {
    bus: PeerBus,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.bus.set_busy(false, "");
    }
}

async fn wait_peer_free(base: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match reqwest::get(format!("{}/v1/state", base)).await {
            Ok(resp) if resp.status().is_success() => {
                let busy = resp
                    .json::<serde_json::Value>()
                    .await
                    .ok()
                    .and_then(|v| v.get("busy").and_then(|b| b.as_bool()))
                    .unwrap_or(false);
                if !busy {
                    return true;
                }
            }
            _ => return true, // peer unreachable: do not block on it
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Minimal HTTP/1.1 server for the three v1 routes, on a dedicated thread.
fn serve(inner: Arc<Inner>, host: &str, port: u16) {
    let listener = match TcpListener::bind((host, port)) {
        Ok(l) => l,
        Err(_) => return, // port in use: run without the bus
    };
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let inner = inner.clone();
        std::thread::spawn(move || {
            let _ = handle(stream, &inner);
        });
    }
}

fn handle(mut stream: TcpStream, inner: &Inner) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("/").to_string();

    let mut content_length = 0usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            break;
        }
        let header = header.trim().to_string();
        if header.is_empty() {
            break;
        }
        if let Some((k, v)) = header.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        use std::io::Read;
        reader.read_exact(&mut body)?;
    }

    let (status, payload): (&str, String) = match (method.as_str(), path.as_str()) {
        ("GET", "/v1/info") => (
            "200 OK",
            json!({"name": inner.name, "kind": inner.kind, "version": inner.version}).to_string(),
        ),
        ("GET", "/v1/state") => {
            let b = inner.busy.lock().ok();
            let (on, detail) = b
                .map(|b| (b.on, b.detail.clone()))
                .unwrap_or((false, String::new()));
            ("200 OK", json!({"busy": on, "detail": detail}).to_string())
        }
        ("POST", "/v1/events") => ("200 OK", json!({}).to_string()),
        _ => ("404 Not Found", "{}".into()),
    };

    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}
