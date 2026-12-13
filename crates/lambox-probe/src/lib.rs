//! `lambox-probe`: a throwaway server that stands in for `lambox-init` during the live platform
//! tests (`docs/design/TEST-PLAN.md`). It answers the six lifecycle hooks, records everything
//! it sees, and offers endpoints for upload, download and WebSocket behavior. It is never
//! shipped and must never be given real credentials: it records request headers on purpose.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The six lifecycle hooks, served at `/aws/lambda-microvms/runtime/v1/<hook>`.
pub const HOOKS: [&str; 6] = ["ready", "validate", "run", "resume", "suspend", "terminate"];

const MAX_EVENTS: usize = 1000;
const MAX_RECORDED_BODY: usize = 64 * 1024;

/// How the probe answers one hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HookSpec {
    pub status: u16,
    pub delay_ms: u64,
    /// Answer the first N calls with `fail_status` and no delay.
    pub fail_first: u32,
    pub fail_status: u16,
    pub body: String,
}

impl Default for HookSpec {
    fn default() -> Self {
        Self {
            status: 200,
            delay_ms: 0,
            fail_first: 0,
            fail_status: 503,
            body: String::new(),
        }
    }
}

/// Parse `name=status[:delay_ms]`, for example `resume=200:10000`.
pub fn parse_hook_arg(arg: &str) -> Result<(String, HookSpec), String> {
    let (name, rest) = arg
        .split_once('=')
        .ok_or_else(|| format!("{arg:?}: expected name=status[:delay_ms]"))?;
    if !HOOKS.contains(&name) {
        return Err(format!("{name:?} is not a hook; expected one of {HOOKS:?}"));
    }
    let (status, delay) = match rest.split_once(':') {
        Some((s, d)) => (s, Some(d)),
        None => (rest, None),
    };
    let status: u16 = status
        .parse()
        .map_err(|_| format!("{status:?} is not a status code"))?;
    let delay_ms = match delay {
        Some(d) => d
            .parse()
            .map_err(|_| format!("{d:?} is not a delay in milliseconds"))?,
        None => 0,
    };
    Ok((
        name.to_owned(),
        HookSpec {
            status,
            delay_ms,
            ..HookSpec::default()
        },
    ))
}

/// One thing the probe saw.
#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub seq: u64,
    pub kind: String,
    pub route: String,
    pub method: String,
    pub peer: String,
    pub unix_ms: u128,
    /// Milliseconds since the probe started.
    pub t_ms: u128,
    pub headers: BTreeMap<String, String>,
    pub body: String,
    pub body_len: usize,
    pub note: String,
}

/// Shared probe state.
pub struct Probe {
    started: Instant,
    started_unix_ms: u128,
    nonce: String,
    bind: String,
    ports: Vec<u16>,
    hooks: Mutex<HashMap<String, HookSpec>>,
    events: Mutex<VecDeque<Event>>,
    seq: AtomicU64,
    counters: Mutex<BTreeMap<String, u64>>,
}

type Shared = Arc<Probe>;

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn random_hex() -> String {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    match std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)) {
        Ok(()) => bytes.iter().map(|b| format!("{b:02x}")).collect(),
        // Not a secret: a nonce that tells clones of one snapshot apart.
        Err(_) => format!("{:x}{:x}", unix_ms(), std::process::id()),
    }
}

fn headers_to_map(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in headers {
        let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
        map.entry(name.as_str().to_owned())
            .and_modify(|existing| {
                existing.push_str(", ");
                existing.push_str(&value);
            })
            .or_insert(value);
    }
    map
}

impl Probe {
    pub fn new(bind: &str, ports: Vec<u16>, hook_specs: Vec<(String, HookSpec)>) -> Shared {
        Arc::new(Self {
            started: Instant::now(),
            started_unix_ms: unix_ms(),
            nonce: random_hex(),
            bind: bind.to_owned(),
            ports,
            hooks: Mutex::new(hook_specs.into_iter().collect()),
            events: Mutex::new(VecDeque::new()),
            seq: AtomicU64::new(0),
            counters: Mutex::new(BTreeMap::new()),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &self,
        kind: &str,
        route: &str,
        method: &str,
        peer: SocketAddr,
        headers: &HeaderMap,
        body: &[u8],
        note: String,
    ) {
        let shown = &body[..body.len().min(MAX_RECORDED_BODY)];
        let event = Event {
            seq: self.seq.fetch_add(1, Ordering::SeqCst) + 1,
            kind: kind.to_owned(),
            route: route.to_owned(),
            method: method.to_owned(),
            peer: peer.to_string(),
            unix_ms: unix_ms(),
            t_ms: self.started.elapsed().as_millis(),
            headers: headers_to_map(headers),
            body: String::from_utf8_lossy(shown).into_owned(),
            body_len: body.len(),
            note,
        };
        let mut events = self.events.lock().expect("events lock");
        if events.len() == MAX_EVENTS {
            events.pop_front();
        }
        events.push_back(event);
        drop(events);
        self.bump(kind);
    }

    pub fn bump(&self, counter: &str) {
        *self
            .counters
            .lock()
            .expect("counters lock")
            .entry(counter.to_owned())
            .or_insert(0) += 1;
    }

    /// The status, delay and body for the next call to `hook`.
    fn next_hook_response(&self, hook: &str) -> (u16, u64, String) {
        let mut hooks = self.hooks.lock().expect("hooks lock");
        let spec = hooks.entry(hook.to_owned()).or_default();
        if spec.fail_first > 0 {
            spec.fail_first -= 1;
            (spec.fail_status, 0, String::new())
        } else {
            (spec.status, spec.delay_ms, spec.body.clone())
        }
    }
}

/// The probe's routes.
pub fn router(probe: Shared) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/aws/lambda-microvms/runtime/v1/{hook}", post(hook))
        .route("/_probe/seen", get(seen).delete(clear_seen))
        .route("/_probe/state", get(state))
        .route("/_probe/hooks/{hook}", put(set_hook))
        .route("/_probe/exit", post(exit))
        .route("/_probe/stat", get(stat))
        .route("/_probe/busy", post(busy))
        .route("/_probe/selfcall", post(selfcall))
        .route("/echo/headers", get(echo_headers))
        .route("/echo/upload", put(upload).post(upload))
        .route("/echo/download", get(download))
        .route("/ws/echo", get(ws_echo))
        .with_state(probe)
}

async fn hook(
    State(probe): State<Shared>,
    Path(name): Path<String>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !HOOKS.contains(&name.as_str()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (status, delay_ms, text) = probe.next_hook_response(&name);
    probe.record(
        "hook",
        &name,
        "POST",
        peer,
        &headers,
        &body,
        format!("answering {status} after {delay_ms} ms"),
    );
    if delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        text,
    )
        .into_response()
}

#[derive(Deserialize)]
struct SeenQuery {
    since: Option<u64>,
}

async fn seen(State(probe): State<Shared>, Query(q): Query<SeenQuery>) -> Json<Value> {
    let since = q.since.unwrap_or(0);
    let events: Vec<Event> = probe
        .events
        .lock()
        .expect("events lock")
        .iter()
        .filter(|e| e.seq > since)
        .cloned()
        .collect();
    let counters = probe.counters.lock().expect("counters lock").clone();
    Json(json!({ "events": events, "counters": counters }))
}

async fn clear_seen(State(probe): State<Shared>) -> StatusCode {
    probe.events.lock().expect("events lock").clear();
    probe.counters.lock().expect("counters lock").clear();
    StatusCode::NO_CONTENT
}

fn nspid() -> Option<Vec<u64>> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find_map(|l| l.strip_prefix("NSpid:"))?;
    Some(
        line.split_whitespace()
            .filter_map(|n| n.parse().ok())
            .collect(),
    )
}

/// IPv4 addresses assigned to this host, read from the kernel's route table. Best effort:
/// empty when `/proc/net/fib_trie` is not readable (not Linux, or restricted).
fn local_addrs() -> Vec<String> {
    std::fs::read_to_string("/proc/net/fib_trie")
        .map(|trie| parse_fib_trie(&trie))
        .unwrap_or_default()
}

/// Addresses marked `/32 host LOCAL` in the text of `/proc/net/fib_trie`.
pub fn parse_fib_trie(trie: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut last_addr: Option<&str> = None;
    for line in trie.lines() {
        let trimmed = line.trim();
        if let Some(addr) = trimmed.strip_prefix("|-- ") {
            last_addr = Some(addr);
        } else if trimmed.contains("/32 host LOCAL")
            && let Some(addr) = last_addr
            && !found.iter().any(|a| a == addr)
        {
            found.push(addr.to_owned());
        }
    }
    found
}

#[cfg(unix)]
fn parent_pid() -> Option<u32> {
    Some(std::os::unix::process::parent_id())
}

#[cfg(not(unix))]
fn parent_pid() -> Option<u32> {
    None
}

async fn state(State(probe): State<Shared>) -> Json<Value> {
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "arch": std::env::consts::ARCH,
        "pid": std::process::id(),
        "ppid": parent_pid(),
        "nspid": nspid(),
        "argv": std::env::args().collect::<Vec<_>>(),
        "nonce": probe.nonce,
        "bind": probe.bind,
        "ports": probe.ports,
        "addrs": local_addrs(),
        "started_unix_ms": probe.started_unix_ms,
        "uptime_ms": probe.started.elapsed().as_millis(),
        "now_unix_ms": unix_ms(),
    }))
}

async fn set_hook(
    State(probe): State<Shared>,
    Path(name): Path<String>,
    Json(spec): Json<HookSpec>,
) -> StatusCode {
    if !HOOKS.contains(&name.as_str()) {
        return StatusCode::NOT_FOUND;
    }
    probe.hooks.lock().expect("hooks lock").insert(name, spec);
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
struct ExitQuery {
    code: Option<i32>,
    after_ms: Option<u64>,
}

#[derive(Deserialize)]
struct StatQuery {
    path: String,
}

/// The machine type in an ELF header (`e_machine`): 0xB7 is aarch64, 0x3E is x86_64.
pub fn elf_machine(header: &[u8]) -> Option<u16> {
    if header.len() < 20 || &header[..4] != b"\x7fELF" {
        return None;
    }
    // Byte 5 is the data encoding: 1 little endian, 2 big endian.
    let bytes = [header[18], header[19]];
    Some(if header[5] == 2 {
        u16::from_be_bytes(bytes)
    } else {
        u16::from_le_bytes(bytes)
    })
}

/// Say whether a path exists in the guest and, for an ELF file, which architecture it is for.
/// For the image-build tests (T14, T15): did a `COPY --from` land, and which manifest of a
/// multi-architecture base image did the build pick.
async fn stat(Query(q): Query<StatQuery>) -> Json<Value> {
    use std::io::Read;
    let Ok(meta) = std::fs::metadata(&q.path) else {
        return Json(json!({ "path": q.path, "exists": false }));
    };
    let mut header = [0u8; 32];
    let read = std::fs::File::open(&q.path)
        .and_then(|mut f| f.read(&mut header))
        .unwrap_or(0);
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        Some(format!("{:o}", meta.permissions().mode() & 0o7777))
    };
    #[cfg(not(unix))]
    let mode: Option<String> = None;
    Json(json!({
        "path": q.path,
        "exists": true,
        "is_file": meta.is_file(),
        "is_dir": meta.is_dir(),
        "size": meta.len(),
        "mode": mode,
        "elf_machine": elf_machine(&header[..read]),
    }))
}

#[derive(Deserialize)]
struct BusyQuery {
    secs: Option<u64>,
    threads: Option<usize>,
}

/// Keep `threads` CPU cores busy for `secs` seconds from inside the guest, with no traffic.
/// For the idle-timer test (T10): does guest work keep a VM awake?
async fn busy(
    State(probe): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<BusyQuery>,
) -> StatusCode {
    let secs = q.secs.unwrap_or(60).min(3600);
    let threads = q.threads.unwrap_or(1).clamp(1, 16);
    probe.record(
        "busy",
        "/_probe/busy",
        "POST",
        peer,
        &headers,
        b"",
        format!("{threads} thread(s) for {secs} s"),
    );
    for _ in 0..threads {
        tokio::task::spawn_blocking(move || {
            let end = Instant::now() + Duration::from_secs(secs);
            let mut x: u64 = 1;
            while Instant::now() < end {
                for _ in 0..100_000 {
                    x = std::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
                }
            }
        });
    }
    StatusCode::ACCEPTED
}

#[derive(Deserialize)]
struct SelfcallQuery {
    every_ms: Option<u64>,
    count: Option<u64>,
    /// Call this port instead of the probe's own (for example the daemon's, to see what it
    /// answers a process in the guest). The probe's own port by default.
    port: Option<u16>,
    /// Path to request. `/healthz` by default.
    path: Option<String>,
}

/// Make `count` requests to this probe's own first port, from inside the guest, one every
/// `every_ms`. For the idle-timer test (T10): does traffic that never leaves the guest keep
/// a VM awake? Completed calls are counted under `selfcall` in `/_probe/seen`.
async fn selfcall(
    State(probe): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<SelfcallQuery>,
) -> StatusCode {
    let every = Duration::from_millis(q.every_ms.unwrap_or(5000).max(10));
    let count = q.count.unwrap_or(60).min(100_000);
    let Some(port) = q.port.or_else(|| probe.ports.first().copied()) else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    let path = q.path.clone().unwrap_or_else(|| "/healthz".into());
    if !path.starts_with('/') || path.contains(['\r', '\n', ' ']) {
        return StatusCode::BAD_REQUEST;
    }
    probe.record(
        "selfcall_start",
        "/_probe/selfcall",
        "POST",
        peer,
        &headers,
        b"",
        format!(
            "{count} calls to 127.0.0.1:{port}{path} every {} ms",
            every.as_millis()
        ),
    );
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        for _ in 0..count {
            tokio::time::sleep(every).await;
            if let Ok(mut stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await
                && stream.write_all(request.as_bytes()).await.is_ok()
            {
                let mut answer = Vec::new();
                let _ = stream.read_to_end(&mut answer).await;
                probe.bump("selfcall");
                // What the other side said, so a driver can read it from /_probe/seen.
                let text = String::from_utf8_lossy(&answer);
                let status = text.lines().next().unwrap_or("").to_string();
                let body: String = text
                    .split("\r\n\r\n")
                    .nth(1)
                    .unwrap_or("")
                    .chars()
                    .take(300)
                    .collect();
                let me = SocketAddr::from(([127, 0, 0, 1], port));
                probe.record(
                    "selfcall_result",
                    &path,
                    "GET",
                    me,
                    &HeaderMap::new(),
                    body.as_bytes(),
                    status,
                );
            }
        }
    });
    StatusCode::ACCEPTED
}

async fn exit(
    State(probe): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<ExitQuery>,
) -> StatusCode {
    let code = q.code.unwrap_or(0);
    let after = q.after_ms.unwrap_or(0);
    probe.record(
        "exit",
        "/_probe/exit",
        "POST",
        peer,
        &headers,
        b"",
        format!("exit {code} in {after} ms"),
    );
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(after)).await;
        std::process::exit(code);
    });
    StatusCode::ACCEPTED
}

async fn echo_headers(
    State(probe): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Json<Value> {
    probe.record(
        "request",
        "/echo/headers",
        "GET",
        peer,
        &headers,
        b"",
        String::new(),
    );
    Json(json!({ "headers": headers_to_map(&headers), "peer": peer.to_string() }))
}

async fn upload(
    State(probe): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let started = Instant::now();
    let mut stream = body.into_data_stream();
    let mut hasher = Sha256::new();
    let (mut bytes, mut chunks) = (0u64, 0u64);
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(data) => {
                hasher.update(&data);
                bytes += data.len() as u64;
                chunks += 1;
            }
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    format!("body error after {bytes} bytes: {err}"),
                )
                    .into_response();
            }
        }
    }
    let sha256: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let header = |name: header::HeaderName| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    probe.record(
        "upload",
        "/echo/upload",
        "PUT",
        peer,
        &headers,
        b"",
        format!("{bytes} bytes in {chunks} chunks"),
    );
    Json(json!({
        "bytes": bytes,
        "chunks": chunks,
        "sha256": sha256,
        "content_length_header": header(header::CONTENT_LENGTH),
        "transfer_encoding_header": header(header::TRANSFER_ENCODING),
        "elapsed_ms": started.elapsed().as_millis(),
    }))
    .into_response()
}

/// The byte at `offset` in every download. A client can check any slice without the rest.
pub fn pattern_byte(offset: u64) -> u8 {
    (offset % 251) as u8
}

/// A `Range` header that no byte of the body satisfies (answered with 416).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unsatisfiable;

/// Parse one `Range: bytes=...` header for a body of `total` bytes.
///
/// `Ok(None)`: no usable range, serve everything. `Ok(Some((start, end)))`: an inclusive
/// byte range. `Err(Unsatisfiable)`: a range that cannot be satisfied (416).
pub fn parse_range(header: &str, total: u64) -> Result<Option<(u64, u64)>, Unsatisfiable> {
    let Some(spec) = header.trim().strip_prefix("bytes=") else {
        return Ok(None);
    };
    if spec.contains(',') {
        return Ok(None);
    }
    let Some((first, last)) = spec.split_once('-') else {
        return Ok(None);
    };
    if total == 0 {
        return Err(Unsatisfiable);
    }
    match (first.trim().parse::<u64>(), last.trim().parse::<u64>()) {
        (Ok(start), Ok(end)) if start <= end && start < total => {
            Ok(Some((start, end.min(total - 1))))
        }
        (Ok(start), Err(_)) if last.trim().is_empty() && start < total => {
            Ok(Some((start, total - 1)))
        }
        (Err(_), Ok(suffix)) if first.trim().is_empty() && suffix > 0 => {
            Ok(Some((total.saturating_sub(suffix), total - 1)))
        }
        (Ok(_), _) | (_, Ok(_)) => Err(Unsatisfiable),
        _ => Ok(None),
    }
}

#[derive(Deserialize)]
struct DownloadQuery {
    bytes: Option<u64>,
    chunk: Option<usize>,
    delay_ms: Option<u64>,
    chunked: Option<bool>,
}

async fn download(
    State(probe): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<DownloadQuery>,
) -> Response {
    let total = q.bytes.unwrap_or(1 << 20);
    let chunk = q.chunk.unwrap_or(64 * 1024).clamp(1, 4 << 20) as u64;
    let delay_ms = q.delay_ms.unwrap_or(0);
    let range_header = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let (start, end_inclusive, partial) =
        match range_header.as_deref().map(|h| parse_range(h, total)) {
            Some(Ok(Some((s, e)))) => (s, e, true),
            Some(Err(Unsatisfiable)) => {
                return (
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(header::CONTENT_RANGE, format!("bytes */{total}"))],
                )
                    .into_response();
            }
            _ => (0, total.saturating_sub(1), false),
        };
    let len = if total == 0 {
        0
    } else {
        end_inclusive - start + 1
    };
    probe.record(
        "download",
        "/echo/download",
        "GET",
        peer,
        &headers,
        b"",
        format!("{len} bytes from {start}, chunk {chunk}, delay {delay_ms} ms"),
    );

    let end = start + len;
    let stream = futures_util::stream::unfold((start, true), move |(pos, first)| async move {
        if pos >= end {
            return None;
        }
        if !first && delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        let n = chunk.min(end - pos);
        let buf: Vec<u8> = (0..n).map(|i| pattern_byte(pos + i)).collect();
        Some((
            Ok::<_, std::convert::Infallible>(Bytes::from(buf)),
            (pos + n, false),
        ))
    });

    let mut response = Response::builder()
        .status(if partial {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::ACCEPT_RANGES, "bytes");
    if partial {
        response = response.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end_inclusive}/{total}"),
        );
    }
    if !q.chunked.unwrap_or(false) {
        response = response.header(header::CONTENT_LENGTH, len);
    }
    response
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(Deserialize)]
struct WsQuery {
    /// Send a WebSocket ping every N ms.
    ping_ms: Option<u64>,
    /// Send a text message every N ms.
    send_every_ms: Option<u64>,
    /// Pad each periodic message to this many bytes.
    pad: Option<usize>,
}

async fn ws_echo(
    State(probe): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<WsQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    probe.record(
        "ws_open",
        "/ws/echo",
        "GET",
        peer,
        &headers,
        b"",
        String::new(),
    );
    let seen = headers_to_map(&headers);
    ws.on_upgrade(move |socket| ws_session(probe, peer, socket, q, seen))
}

async fn tick_opt(interval: &mut Option<tokio::time::Interval>) {
    match interval {
        Some(i) => {
            i.tick().await;
        }
        None => std::future::pending::<()>().await,
    }
}

fn interval_ms(ms: Option<u64>) -> Option<tokio::time::Interval> {
    ms.filter(|m| *m > 0).map(|m| {
        let mut i = tokio::time::interval(Duration::from_millis(m));
        i.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        i
    })
}

async fn ws_session(
    probe: Shared,
    peer: SocketAddr,
    mut socket: WebSocket,
    q: WsQuery,
    request_headers: BTreeMap<String, String>,
) {
    let started = Instant::now();
    let hello = json!({ "event": "hello", "headers": request_headers, "t_ms": probe.started.elapsed().as_millis() });
    if socket
        .send(Message::Text(hello.to_string().into()))
        .await
        .is_err()
    {
        return;
    }
    let mut ping = interval_ms(q.ping_ms);
    let mut ticker = interval_ms(q.send_every_ms);
    let (mut received, mut pongs, mut ticks) = (0u64, 0u64, 0u64);
    let reason = loop {
        tokio::select! {
            msg = socket.recv() => match msg {
                Some(Ok(Message::Text(text))) => {
                    received += 1;
                    if socket.send(Message::Text(text)).await.is_err() { break "send failed".to_owned(); }
                }
                Some(Ok(Message::Binary(data))) => {
                    received += 1;
                    if socket.send(Message::Binary(data)).await.is_err() { break "send failed".to_owned(); }
                }
                Some(Ok(Message::Pong(_))) => pongs += 1,
                Some(Ok(Message::Ping(_))) => {}
                Some(Ok(Message::Close(frame))) => break format!("client closed: {frame:?}"),
                Some(Err(err)) => break format!("error: {err}"),
                None => break "connection ended".to_owned(),
            },
            () = tick_opt(&mut ping) => {
                if socket.send(Message::Ping(Bytes::new())).await.is_err() { break "ping failed".to_owned(); }
            }
            () = tick_opt(&mut ticker) => {
                ticks += 1;
                let mut text = json!({ "event": "tick", "n": ticks, "t_ms": probe.started.elapsed().as_millis() }).to_string();
                if let Some(pad) = q.pad {
                    while text.len() < pad { text.push(' '); }
                }
                if socket.send(Message::Text(text.into())).await.is_err() { break "tick failed".to_owned(); }
            }
        }
    };
    let note = format!(
        "{reason}; open {} ms; received {received}, pongs {pongs}, ticks {ticks}",
        started.elapsed().as_millis()
    );
    probe.record(
        "ws_close",
        "/ws/echo",
        "GET",
        peer,
        &HeaderMap::new(),
        b"",
        note,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_args_parse_status_and_delay() {
        let (name, spec) = parse_hook_arg("resume=200:10000").unwrap();
        assert_eq!(name, "resume");
        assert_eq!((spec.status, spec.delay_ms), (200, 10000));
        assert_eq!(parse_hook_arg("ready=503").unwrap().1.status, 503);
    }

    #[test]
    fn hook_args_reject_unknown_hooks_and_junk() {
        assert!(parse_hook_arg("nope=200").is_err());
        assert!(parse_hook_arg("ready").is_err());
        assert!(parse_hook_arg("ready=abc").is_err());
        assert!(parse_hook_arg("ready=200:x").is_err());
    }

    #[test]
    fn fail_first_counts_down_then_uses_the_configured_status() {
        let probe = Probe::new(
            "127.0.0.1",
            vec![],
            vec![(
                "ready".into(),
                HookSpec {
                    fail_first: 2,
                    ..HookSpec::default()
                },
            )],
        );
        assert_eq!(probe.next_hook_response("ready").0, 503);
        assert_eq!(probe.next_hook_response("ready").0, 503);
        assert_eq!(probe.next_hook_response("ready").0, 200);
        assert_eq!(probe.next_hook_response("run").0, 200);
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-99", 1000), Ok(Some((0, 99))));
        assert_eq!(parse_range("bytes=900-", 1000), Ok(Some((900, 999))));
        assert_eq!(parse_range("bytes=-100", 1000), Ok(Some((900, 999))));
        assert_eq!(parse_range("bytes=990-5000", 1000), Ok(Some((990, 999))));
        assert_eq!(parse_range("bytes=1000-1001", 1000), Err(Unsatisfiable));
        assert_eq!(parse_range("bytes=5-1", 1000), Err(Unsatisfiable));
        assert_eq!(parse_range("bytes=0-1,5-6", 1000), Ok(None));
        assert_eq!(parse_range("items=0-1", 1000), Ok(None));
        assert_eq!(parse_range("bytes=0-1", 0), Err(Unsatisfiable));
    }

    #[test]
    fn local_addresses_are_read_from_the_route_table() {
        let sample = "Main:\n  +-- 10.1.2.0/24 2 0 2\n     |-- 10.1.2.0\n        /32 link BROADCAST\n     |-- 10.1.2.7\n        /32 host LOCAL\n     |-- 10.1.2.255\n        /32 link BROADCAST\n  +-- 127.0.0.0/8 2 0 2\n     |-- 127.0.0.1\n        /32 host LOCAL\n     |-- 127.0.0.1\n        /32 host LOCAL\n";
        assert_eq!(parse_fib_trie(sample), ["10.1.2.7", "127.0.0.1"]);
        assert!(parse_fib_trie("").is_empty());
    }

    #[test]
    fn elf_machine_reads_the_architecture_from_the_header() {
        let mut header = [0u8; 20];
        header[..4].copy_from_slice(b"\x7fELF");
        header[5] = 1;
        header[18] = 0xB7;
        assert_eq!(elf_machine(&header), Some(0xB7));
        header[18] = 0x3E;
        assert_eq!(elf_machine(&header), Some(0x3E));
        header[5] = 2;
        header[18] = 0x00;
        header[19] = 0xB7;
        assert_eq!(elf_machine(&header), Some(0xB7));
        assert_eq!(elf_machine(b"#!/bin/sh\n and some more text"), None);
        assert_eq!(elf_machine(b"\x7fELF"), None);
    }

    #[test]
    fn the_pattern_repeats_every_251_bytes() {
        assert_eq!(pattern_byte(0), 0);
        assert_eq!(pattern_byte(250), 250);
        assert_eq!(pattern_byte(251), 0);
        assert_eq!(pattern_byte(251 * 1000 + 7), 7);
    }

    #[test]
    fn the_event_log_is_bounded() {
        let probe = Probe::new("127.0.0.1", vec![], vec![]);
        let peer: SocketAddr = "127.0.0.1:1".parse().unwrap();
        for _ in 0..(MAX_EVENTS + 10) {
            probe.record(
                "request",
                "/x",
                "GET",
                peer,
                &HeaderMap::new(),
                b"",
                String::new(),
            );
        }
        let events = probe.events.lock().unwrap();
        assert_eq!(events.len(), MAX_EVENTS);
        assert_eq!(events.back().unwrap().seq, (MAX_EVENTS + 10) as u64);
    }
}
