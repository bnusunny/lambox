//! Client for the `lambox-init` control API (`docs/design/PROTOCOL-DRAFT.md`).
//!
//! A [`Daemon`] reaches one VM's daemon, either through the platform endpoint (minting and
//! refreshing a proxy token scoped to the daemon port) or directly at a base URL (a local
//! daemon in tests). Every request carries the protocol version. The daemon has no token of
//! its own: the platform's endpoint and its IAM-controlled auth token are the gate.

use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{SinkExt, Stream, StreamExt, TryStreamExt};
use lambox_proto::{
    ApiError, DaemonState, ExecInfo, ExecList, ExecResult, ExecSignalRequest, ExecStartRequest,
    FsManifest, FsRemoveRequest, FsRemoveResult, FsStat, FsTarResult, FsWriteResult, Health,
    HomeFlush, HomeInfo, HomeSpec, PROTO_HEADER, PROTO_VERSION, SessionInfo, SessionList,
    SessionSpec,
};
use reqwest::Method;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

use crate::error::{Error, Result};

/// The daemon's port in every lambox image.
pub const DAEMON_PORT: u16 = 9100;
/// How long a minted proxy token lives, and how early it is replaced.
const PROXY_TOKEN_MINUTES: i32 = 30;
const PROXY_TOKEN_MARGIN: Duration = Duration::from_secs(300);

/// How long a retryable answer is retried before it is returned.
const RETRY_WINDOW: Duration = Duration::from_secs(60);
/// One attempt of a control request (health, exec start, ack...). The daemon answers these at
/// once, so an attempt that takes longer is stalled and is retried.
const ATTEMPT_TIMEOUT: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 20_000 });
/// One attempt to open a WebSocket. The daemon answers an upgrade at once and the platform in
/// about 2 s even with ten opening together, so a longer wait is a lost attempt.
const WS_OPEN_TIMEOUT: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 10_000 });
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether a request may be sent again after an attempt whose outcome is unknown (a timeout
/// or a dropped connection), and how long one attempt may take.
#[derive(Clone, Copy)]
struct Retry {
    idempotent: bool,
    attempt_timeout: Option<Duration>,
}

/// A control request: idempotent, short attempts.
const CONTROL: Retry = Retry {
    idempotent: true,
    attempt_timeout: Some(ATTEMPT_TIMEOUT),
};

/// A signal: sent twice, it would be delivered twice.
const ONCE: Retry = Retry {
    idempotent: false,
    attempt_timeout: Some(ATTEMPT_TIMEOUT),
};

/// A request that may run for minutes (a home restore or flush): no attempt timeout, and no
/// resend after an unknown outcome, because the daemon answers a second flush with a conflict
/// while the first still runs. Answers that say they are retryable are still retried.
const LONG: Retry = Retry {
    idempotent: false,
    attempt_timeout: None,
};

/// A download: idempotent, and as long as the data takes.
const TRANSFER: Retry = Retry {
    idempotent: true,
    attempt_timeout: None,
};

/// Retry `e`? Answers say so themselves; an attempt that did not complete is retried only when
/// sending the request twice is harmless.
fn should_retry(e: &Error, retry: Retry) -> bool {
    match e {
        Error::Transport(_) => retry.idempotent,
        other => other.retryable(),
    }
}

/// The wait before the next attempt: `delay` plus up to `delay` again at random, so clients
/// refused together do not retry together.
fn jittered(delay: Duration) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let r = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    delay + delay.mul_f64((r % 1000) as f64 / 1000.0)
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .expect("the HTTP client builds with its TLS backend")
}

type WsStream = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>;

// ---------------------------------------------------------------------------------- auth

/// How requests get past the platform's endpoint.
#[derive(Clone)]
enum Access {
    /// No platform in the way: a daemon at a plain URL.
    Direct,
    Platform(Arc<PlatformAccess>),
}

struct PlatformAccess {
    client: aws_sdk_lambdamicrovms::Client,
    microvm_id: String,
    port: u16,
    cached: Mutex<Option<(String, Instant)>>,
}

impl PlatformAccess {
    async fn token(&self, fresh: bool) -> Result<String> {
        let mut cached = self.cached.lock().await;
        if !fresh
            && let Some((token, expires)) = cached.as_ref()
            && Instant::now() + PROXY_TOKEN_MARGIN < *expires
        {
            return Ok(token.clone());
        }
        let response = self
            .client
            .create_microvm_auth_token()
            .microvm_identifier(&self.microvm_id)
            .expiration_in_minutes(PROXY_TOKEN_MINUTES)
            .allowed_ports(aws_sdk_lambdamicrovms::types::PortSpecification::Port(
                i32::from(self.port),
            ))
            .send()
            .await
            .map_err(crate::error::aws)?;
        let token = response
            .auth_token
            .get("X-aws-proxy-auth")
            .cloned()
            .ok_or_else(|| {
                Error::Invalid("CreateMicrovmAuthToken returned no X-aws-proxy-auth".into())
            })?;
        let expires = Instant::now() + Duration::from_secs(PROXY_TOKEN_MINUTES as u64 * 60);
        *cached = Some((token.clone(), expires));
        Ok(token)
    }
}

// -------------------------------------------------------------------------------- client

#[derive(Clone)]
pub struct Daemon {
    http: reqwest::Client,
    /// `https://<endpoint>` or `http://127.0.0.1:<port>`, no trailing slash.
    base: String,
    access: Access,
    port: u16,
    /// Whether the daemon serves the one-request exec (`exec-start-stream` in its health
    /// features). Learned from the first health answer and shared by clones of this handle.
    start_stream: Arc<std::sync::Mutex<Option<bool>>>,
    /// The background health requests of [`Daemon::keepalive`], stopped when the last clone of
    /// this handle is dropped.
    keepalive: Option<Arc<KeepaliveTask>>,
}

/// Aborts the keepalive task with the last handle that holds it.
struct KeepaliveTask(tokio::task::JoinHandle<()>);

impl Drop for KeepaliveTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The health feature of a daemon that starts and streams an exec on one socket.
pub const FEATURE_EXEC_START_STREAM: &str = "exec-start-stream";

/// The health feature of a daemon that serves `GET /v1/fs/manifest` and `POST /v1/fs/remove`.
pub const FEATURE_FS_MANIFEST: &str = "fs-manifest";

/// Options for a single-file upload.
#[derive(Debug, Clone, Default)]
pub struct UploadOptions {
    /// Octal permission bits, for example `0o644`.
    pub mode: Option<u32>,
    pub mkdirs: bool,
    pub user: Option<String>,
}

/// Whether `host_port` (`127.0.0.1:9100`, `localhost`, `[::1]:80`) names this machine.
fn is_loopback_host(host_port: &str) -> bool {
    let host = host_port.split('/').next().unwrap_or_default();
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => host.split(':').next().unwrap_or_default(),
    };
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

impl Daemon {
    /// A daemon at a plain base URL, with no platform in front (a local daemon).
    pub fn direct(base_url: &str) -> Self {
        Self {
            http: http_client(),
            base: base_url.trim_end_matches('/').to_string(),
            access: Access::Direct,
            port: DAEMON_PORT,
            start_stream: Arc::default(),
            keepalive: None,
        }
    }

    /// A VM's daemon through the platform endpoint `endpoint` (the host from `GetMicrovm`).
    pub fn platform(
        client: aws_sdk_lambdamicrovms::Client,
        microvm_id: &str,
        endpoint: &str,
    ) -> Self {
        let host = endpoint
            .trim_start_matches("https://")
            .trim_end_matches('/');
        // The platform's endpoints are always `https`. A loopback `http://` endpoint is taken
        // as given, so a local stand-in for the platform can be reached.
        let base = match endpoint.strip_prefix("http://") {
            Some(rest) if is_loopback_host(rest) => {
                format!("http://{}", rest.trim_end_matches('/'))
            }
            _ => format!("https://{host}"),
        };
        Self {
            http: http_client(),
            base,
            access: Access::Platform(Arc::new(PlatformAccess {
                client,
                microvm_id: microvm_id.to_string(),
                port: DAEMON_PORT,
                cached: Mutex::new(None),
            })),
            port: DAEMON_PORT,
            start_stream: Arc::default(),
            keepalive: None,
        }
    }

    /// Keep the VM from an idle suspend while this handle, or a clone of it, is alive: every
    /// `interval` a background task asks the daemon for its health. The platform counts a
    /// request from outside as activity (`PLATFORM-FINDINGS.md`, T24), and an open tunnel or
    /// exec stream with no traffic is not. Choose an interval well under the VM's idle limit
    /// (half is safe). A failed request is skipped and the next tick tries again. A request to
    /// a suspended VM resumes it (with auto-resume on), so drop the handle before suspending a
    /// VM on purpose. Needs a running tokio runtime.
    pub fn keepalive(mut self, interval: Duration) -> Result<Self> {
        if interval.is_zero() {
            return Err(Error::Invalid(
                "the keepalive interval must be above 0".into(),
            ));
        }
        // The task holds a handle without the guard, or it would keep itself alive.
        let probe = Self {
            keepalive: None,
            ..self.clone()
        };
        self.keepalive = Some(Arc::new(KeepaliveTask(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await; // the first tick is immediate; the caller has just used the VM
            loop {
                ticker.tick().await;
                let _ = probe.health().await;
            }
        }))));
        Ok(self)
    }

    async fn proxy_token(&self, fresh: bool) -> Result<Option<String>> {
        match &self.access {
            Access::Direct => Ok(None),
            Access::Platform(p) => p.token(fresh).await.map(Some),
        }
    }

    async fn headers(&self, fresh: bool) -> Result<Vec<(&'static str, String)>> {
        let mut headers = vec![(PROTO_HEADER, PROTO_VERSION.to_string())];
        if let Some(proxy) = self.proxy_token(fresh).await? {
            headers.push(("X-aws-proxy-auth", proxy));
            headers.push(("X-aws-proxy-port", self.port.to_string()));
        }
        Ok(headers)
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<reqwest::Body>,
        fresh: bool,
        timeout: Option<Duration>,
    ) -> Result<reqwest::Response> {
        let mut request = self.http.request(method, format!("{}{path}", self.base));
        for (k, v) in self.headers(fresh).await? {
            request = request.header(k, v);
        }
        if let Some(body) = body {
            request = request.body(body);
        }
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        let response = request.send().await?;
        check(response).await
    }

    /// Send a request whose body can be rebuilt, retrying while the answer is retryable (a
    /// VM resuming answers 502 or 503 for a moment, its endpoint answers 429 over its request
    /// rate), and after a timeout or dropped connection when `retry` says the request is
    /// idempotent. A 403 from the platform retries once with a freshly minted proxy token.
    async fn retrying(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        retry: Retry,
    ) -> Result<reqwest::Response> {
        let deadline = Instant::now() + RETRY_WINDOW;
        let mut delay = Duration::from_millis(250);
        let mut fresh = false;
        loop {
            let attempt = self
                .request(
                    method.clone(),
                    path,
                    body.clone().map(reqwest::Body::from),
                    fresh,
                    retry.attempt_timeout,
                )
                .await;
            match attempt {
                Err(Error::Http { status: 403, .. })
                    if !fresh && matches!(self.access, Access::Platform(_)) =>
                {
                    fresh = true
                }
                Err(e) if should_retry(&e, retry) && Instant::now() + delay < deadline => {
                    tokio::time::sleep(jittered(delay)).await;
                    delay = (delay * 2).min(Duration::from_secs(4));
                }
                other => return other,
            }
        }
    }

    async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<T> {
        self.json_with(method, path, body, CONTROL).await
    }

    async fn json_with<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        retry: Retry,
    ) -> Result<T> {
        let response = self.retrying(method, path, body, retry).await?;
        response
            .json::<T>()
            .await
            .map_err(|e| Error::Invalid(format!("unexpected response from {path}: {e}")))
    }

    // ------------------------------------------------------------------------- health

    pub async fn health(&self) -> Result<Health> {
        let health: Health = self.json(Method::GET, "/v1/health", None).await?;
        crate::check_daemon_proto(health.proto).map_err(Error::Proto)?;
        let serves = health
            .features
            .iter()
            .any(|f| f == FEATURE_EXEC_START_STREAM);
        *self.start_stream.lock().expect("feature lock") = Some(serves);
        Ok(health)
    }

    /// Whether [`Daemon::exec_run`] starts execs on their stream socket, asking the daemon's
    /// health once per handle.
    pub async fn serves_exec_start_stream(&self) -> Result<bool> {
        let known = *self.start_stream.lock().expect("feature lock");
        match known {
            Some(serves) => Ok(serves),
            None => Ok(self
                .health()
                .await?
                .features
                .iter()
                .any(|f| f == FEATURE_EXEC_START_STREAM)),
        }
    }

    /// Override what the daemon's health said about `exec-start-stream`: `Some(false)` makes
    /// [`Daemon::exec_run`] use the three-request path. For tests of that path.
    #[doc(hidden)]
    pub fn set_exec_start_stream(&self, serves: Option<bool>) {
        *self.start_stream.lock().expect("feature lock") = serves;
    }

    /// Check that the API answers (the VM started, and this caller is served).
    pub async fn ping(&self) -> Result<()> {
        self.retrying(Method::GET, "/v1/ping", None, CONTROL)
            .await
            .map(|_| ())
    }

    /// Wait until the daemon reports `ready` and serves this caller.
    pub async fn wait_ready(&self, timeout: Duration) -> Result<Health> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.health().await {
                Ok(h) if h.state == DaemonState::Ready => {
                    self.ping().await?;
                    return Ok(h);
                }
                Ok(_) => {}
                Err(e) if e.retryable() => {}
                Err(e) => return Err(e),
            }
            if Instant::now() >= deadline {
                return Err(Error::Invalid(
                    "the daemon did not report ready in time".into(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    // ----------------------------------------------------------------------- sessions

    /// Create a session (or get the same one again): a cgroup with a network fence and a
    /// non-root user, for an agent's execs (`PUT /v1/sessions/{id}`). Fails with
    /// `E_SESSION_UNFENCED` on a VM that cannot fence one.
    pub async fn session_put(&self, id: &str, spec: &SessionSpec) -> Result<SessionInfo> {
        let body = serde_json::to_vec(spec).map_err(|e| Error::Invalid(e.to_string()))?;
        self.json(
            Method::PUT,
            &format!("/v1/sessions/{}", encode(id)),
            Some(body),
        )
        .await
    }

    pub async fn session_get(&self, id: &str) -> Result<SessionInfo> {
        self.json(Method::GET, &format!("/v1/sessions/{}", encode(id)), None)
            .await
    }

    pub async fn session_list(&self) -> Result<Vec<SessionInfo>> {
        Ok(self
            .json::<SessionList>(Method::GET, "/v1/sessions", None)
            .await?
            .sessions)
    }

    /// End a session: its processes are killed and its credentials stop working.
    pub async fn session_delete(&self, id: &str) -> Result<()> {
        self.retrying(
            Method::DELETE,
            &format!("/v1/sessions/{}", encode(id)),
            None,
            CONTROL,
        )
        .await
        .map(|_| ())
    }

    // -------------------------------------------------------------------------- home

    /// Mount an S3 Files file system and make `spec.path` persistent (`PUT /v1/home`): the
    /// newest verified generation is restored first. The same spec again returns the same
    /// home; another spec fails with `E_HOME_CONFLICT`. Needs `home`.
    pub async fn home_put(&self, spec: &HomeSpec) -> Result<HomeInfo> {
        let body = serde_json::to_vec(spec).map_err(|e| Error::Invalid(e.to_string()))?;
        self.json_with(Method::PUT, "/v1/home", Some(body), LONG)
            .await
    }

    /// The home this VM has set up, or `E_FS_NOT_FOUND`.
    pub async fn home_get(&self) -> Result<HomeInfo> {
        self.json(Method::GET, "/v1/home", None).await
    }

    /// Write a new generation of the home now, whether or not anything changed.
    pub async fn home_flush(&self) -> Result<HomeFlush> {
        self.json_with(Method::POST, "/v1/home/flush", None, LONG)
            .await
    }

    // --------------------------------------------------------------------------- exec

    /// Start an exec. Safe to retry: the same id with the same request returns the same exec.
    pub async fn exec_start(&self, request: &ExecStartRequest) -> Result<ExecInfo> {
        let body = serde_json::to_vec(request).map_err(|e| Error::Invalid(e.to_string()))?;
        self.json(Method::POST, "/v1/exec", Some(body)).await
    }

    pub async fn exec_get(&self, id: &str) -> Result<ExecInfo> {
        self.json(Method::GET, &format!("/v1/exec/{}", encode(id)), None)
            .await
    }

    pub async fn exec_list(&self) -> Result<Vec<ExecInfo>> {
        Ok(self
            .json::<ExecList>(Method::GET, "/v1/exec", None)
            .await?
            .execs)
    }

    pub async fn exec_signal(&self, id: &str, sig: &str) -> Result<ExecInfo> {
        let body = serde_json::to_vec(&ExecSignalRequest { sig: sig.into() })
            .map_err(|e| Error::Invalid(e.to_string()))?;
        self.json_with(
            Method::POST,
            &format!("/v1/exec/{}/signal", encode(id)),
            Some(body),
            ONCE,
        )
        .await
    }

    pub async fn exec_kill(&self, id: &str) -> Result<ExecInfo> {
        self.json(Method::POST, &format!("/v1/exec/{}/kill", encode(id)), None)
            .await
    }

    pub async fn exec_ack(&self, id: &str) -> Result<()> {
        self.retrying(
            Method::POST,
            &format!("/v1/exec/{}/ack", encode(id)),
            None,
            CONTROL,
        )
        .await
        .map(|_| ())
    }

    /// Open a `start=1` stream and send its start frame: the daemon starts the exec, or
    /// attaches to it when it already runs with this request.
    pub async fn exec_start_stream(
        &self,
        request: &ExecStartRequest,
        offsets: Offsets,
    ) -> Result<ExecStream> {
        let path = format!(
            "/v1/exec/{}/stream?start=1&stdout={}&stderr={}",
            encode(&request.id),
            offsets.stdout,
            offsets.stderr
        );
        let mut stream = ExecStream {
            ws: self.websocket(&path).await?,
            offsets,
        };
        stream
            .control(serde_json::json!({"op": "start", "request": request}))
            .await?;
        Ok(stream)
    }

    /// Open the exec's output stream from the given byte offsets.
    pub async fn exec_stream(&self, id: &str, offsets: Offsets) -> Result<ExecStream> {
        let path = format!(
            "/v1/exec/{}/stream?stdout={}&stderr={}",
            encode(id),
            offsets.stdout,
            offsets.stderr
        );
        Ok(ExecStream {
            ws: self.websocket(&path).await?,
            offsets,
        })
    }

    /// Follow an exec to its end, reconnecting from the last offsets whenever the stream
    /// drops (a suspend and resume drops every WebSocket, `PLATFORM-FINDINGS.md` T11).
    pub fn exec_follow(&self, id: &str) -> ExecFollower {
        ExecFollower {
            daemon: self.clone(),
            id: id.to_string(),
            offsets: Offsets::default(),
            stream: None,
            reconnects: 0,
            start: None,
            seen: false,
            exited: false,
        }
    }

    /// Start an exec and follow it. On a daemon that lists `exec-start-stream` the exec starts
    /// on its stream socket, one request in all (`EXEC-ONE-REQUEST.md`); otherwise this is
    /// [`Daemon::exec_start`] then [`Daemon::exec_follow`]. A start error is returned here on
    /// the old path and by the follower's first [`ExecFollower::next`] on the new one, as the
    /// same [`Error::Api`]. Release the exec with [`ExecFollower::ack`] after the exit.
    pub async fn exec_run(&self, request: &ExecStartRequest) -> Result<ExecFollower> {
        let mut follower = self.exec_follow(&request.id);
        if self.serves_exec_start_stream().await? {
            follower.start = Some(request.clone());
            follower.stream().await?;
        } else {
            self.exec_start(request).await?;
        }
        Ok(follower)
    }

    // ---------------------------------------------------------------------------- fs

    pub async fn stat(&self, path: &str) -> Result<FsStat> {
        self.json(
            Method::GET,
            &format!("/v1/fs/stat?path={}", encode(path)),
            None,
        )
        .await
    }

    /// Download a file. Returns its length (from `Content-Length`) and its bytes.
    pub async fn download(&self, path: &str) -> Result<(Option<u64>, ByteStream)> {
        let response = self
            .retrying(
                Method::GET,
                &format!("/v1/fs/file?path={}", encode(path)),
                None,
                TRANSFER,
            )
            .await?;
        let len = response.content_length();
        Ok((len, Box::pin(response.bytes_stream().map_err(Error::from))))
    }

    /// Upload a file atomically. `body` is streamed, so it is sent once and not retried.
    pub async fn upload(
        &self,
        path: &str,
        body: reqwest::Body,
        options: &UploadOptions,
    ) -> Result<FsWriteResult> {
        let mut query = format!("/v1/fs/file?path={}", encode(path));
        if let Some(mode) = options.mode {
            query.push_str(&format!("&mode={mode:04o}"));
        }
        if options.mkdirs {
            query.push_str("&mkdirs=1");
        }
        if let Some(user) = &options.user {
            query.push_str(&format!("&user={}", encode(user)));
        }
        let response = self
            .request(Method::PUT, &query, Some(body), false, None)
            .await?;
        response
            .json()
            .await
            .map_err(|e| Error::Invalid(format!("unexpected upload response: {e}")))
    }

    /// Extract a tar stream under the directory `path`.
    pub async fn tar_upload(
        &self,
        path: &str,
        body: reqwest::Body,
        mkdirs: bool,
        user: Option<&str>,
    ) -> Result<FsTarResult> {
        let mut query = format!("/v1/fs/tar?path={}", encode(path));
        if mkdirs {
            query.push_str("&mkdirs=1");
        }
        if let Some(user) = user {
            query.push_str(&format!("&user={}", encode(user)));
        }
        let response = self
            .request(Method::PUT, &query, Some(body), false, None)
            .await?;
        response
            .json()
            .await
            .map_err(|e| Error::Invalid(format!("unexpected tar upload response: {e}")))
    }

    /// What is under the directory `path`, sorted, with a SHA-256 per file when `hashes` is
    /// set. Needs the `fs-manifest` feature ([`FEATURE_FS_MANIFEST`]).
    pub async fn fs_manifest(&self, path: &str, hashes: bool) -> Result<FsManifest> {
        let hash = if hashes { "&hash=1" } else { "" };
        self.json(
            Method::GET,
            &format!("/v1/fs/manifest?path={}{hash}", encode(path)),
            None,
        )
        .await
    }

    /// Remove `names` beneath the directory `path`; a directory goes with its contents. Names
    /// that do not exist are skipped, so a repeat is harmless. Needs `fs-manifest`.
    pub async fn fs_remove(&self, path: &str, names: &[String]) -> Result<FsRemoveResult> {
        let body = serde_json::to_vec(&FsRemoveRequest {
            path: path.into(),
            names: names.to_vec(),
        })
        .map_err(|e| Error::Invalid(e.to_string()))?;
        self.json(Method::POST, "/v1/fs/remove", Some(body)).await
    }

    /// A tar of `path`: a directory's contents, or a single file under its base name.
    pub async fn tar_download(&self, path: &str) -> Result<ByteStream> {
        let response = self
            .retrying(
                Method::GET,
                &format!("/v1/fs/tar?path={}", encode(path)),
                None,
                TRANSFER,
            )
            .await?;
        Ok(Box::pin(response.bytes_stream().map_err(Error::from)))
    }

    // --------------------------------------------------------------------------- tcp

    /// Open a tunnel to `127.0.0.1:port` inside the guest.
    pub async fn tcp_open(&self, port: u16) -> Result<Tunnel> {
        Ok(Tunnel {
            ws: self.websocket(&format!("/v1/tcp?port={port}")).await?,
        })
    }

    // ------------------------------------------------------------------- websockets

    /// Open a WebSocket, retrying what `retrying` retries: an open that failed did nothing in
    /// the daemon, so a new attempt is always safe.
    async fn websocket(&self, path: &str) -> Result<WsStream> {
        let deadline = Instant::now() + RETRY_WINDOW;
        let mut delay = Duration::from_millis(250);
        let mut fresh = false;
        loop {
            let scheme = if self.base.starts_with("https://") {
                "wss"
            } else {
                "ws"
            };
            let rest = self
                .base
                .split_once("://")
                .map_or(self.base.as_str(), |(_, r)| r);
            let mut request = format!("{scheme}://{rest}{path}").into_client_request()?;
            let headers = self.headers(fresh).await?;
            for (k, v) in &headers {
                request.headers_mut().insert(
                    *k,
                    HeaderValue::from_str(v).map_err(|e| Error::Invalid(e.to_string()))?,
                );
            }
            // The platform also takes its token as WebSocket subprotocols (TEST-PLAN T1).
            if let Some((_, proxy)) = headers.iter().find(|(k, _)| *k == "X-aws-proxy-auth") {
                let protocols = format!(
                    "lambda-microvms.authentication.{proxy}, lambda-microvms, lambda-microvms.port.{}",
                    self.port
                );
                request.headers_mut().insert(
                    "Sec-WebSocket-Protocol",
                    HeaderValue::from_str(&protocols).map_err(|e| Error::Invalid(e.to_string()))?,
                );
            }
            let connector = tokio_tungstenite::Connector::Rustls(tls_config());
            let attempt = tokio::time::timeout(
                WS_OPEN_TIMEOUT,
                tokio_tungstenite::connect_async_tls_with_config(
                    request,
                    None,
                    false,
                    Some(connector),
                ),
            )
            .await;
            let err = match attempt {
                Ok(Ok((ws, _))) => return Ok(ws),
                Ok(Err(e)) => Error::from(e),
                Err(_) => Error::Transport(format!(
                    "the WebSocket did not open within {:?}",
                    WS_OPEN_TIMEOUT
                )),
            };
            if matches!(err, Error::Http { status: 403, .. })
                && !fresh
                && matches!(self.access, Access::Platform(_))
            {
                fresh = true;
                continue;
            }
            // The daemon's own answer about the stream or tunnel (no such exec, nothing
            // listening on the port) goes back to the caller at once, retryable or not.
            let from_daemon = matches!(err, Error::Api { .. });
            if !from_daemon && should_retry(&err, CONTROL) && Instant::now() + delay < deadline {
                tokio::time::sleep(jittered(delay)).await;
                delay = (delay * 2).min(Duration::from_secs(4));
                continue;
            }
            return Err(err);
        }
    }
}

/// TLS for WebSocket connections, with the provider named explicitly. The AWS SDK and
/// tungstenite enable different rustls providers, so rustls cannot pick a process-wide
/// default, and the SDK must not install one on its caller's behalf.
fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: std::sync::OnceLock<Arc<rustls::ClientConfig>> = std::sync::OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            let config = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .expect("the aws-lc-rs provider supports the default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
            Arc::new(config)
        })
        .clone()
}

async fn check(response: reqwest::Response) -> Result<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.text().await.unwrap_or_default();
    match serde_json::from_str::<ApiError>(&body) {
        Ok(error) => Err(Error::Api {
            status: status.as_u16(),
            error,
        }),
        Err(_) => Err(Error::Http {
            status: status.as_u16(),
            body,
        }),
    }
}

// -------------------------------------------------------------------------------- exec stream

/// Bytes consumed so far on each channel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Offsets {
    pub stdout: u64,
    pub stderr: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecEvent {
    Stdout(Bytes),
    Stderr(Bytes),
    /// Bytes `[from, to)` of `channel` (1 stdout, 2 stderr) were dropped by the daemon's ring.
    Gap {
        channel: u8,
        from: u64,
        to: u64,
    },
    Exit(ExecResult),
}

pub struct ExecStream {
    ws: WsStream,
    offsets: Offsets,
}

impl ExecStream {
    pub fn offsets(&self) -> Offsets {
        self.offsets
    }

    /// The next event. `Ok(None)` means the stream closed without an exit event (dropped).
    pub async fn next(&mut self) -> Result<Option<ExecEvent>> {
        loop {
            let Some(message) = self.ws.next().await else {
                return Ok(None);
            };
            match message? {
                Message::Binary(b) if !b.is_empty() => {
                    let payload = b.slice(1..);
                    match b[0] {
                        1 => {
                            self.offsets.stdout += payload.len() as u64;
                            return Ok(Some(ExecEvent::Stdout(payload)));
                        }
                        2 => {
                            self.offsets.stderr += payload.len() as u64;
                            return Ok(Some(ExecEvent::Stderr(payload)));
                        }
                        3 => {
                            let event: serde_json::Value = serde_json::from_slice(&payload)
                                .map_err(|e| Error::Invalid(format!("bad stream event: {e}")))?;
                            match event["event"].as_str() {
                                Some("exit") => {
                                    let result = serde_json::from_value(event["result"].clone())
                                        .map_err(|e| {
                                            Error::Invalid(format!("bad exit event: {e}"))
                                        })?;
                                    return Ok(Some(ExecEvent::Exit(result)));
                                }
                                Some("gap") => {
                                    let (channel, from, to) = (
                                        event["channel"].as_u64().unwrap_or(0) as u8,
                                        event["from"].as_u64().unwrap_or(0),
                                        event["to"].as_u64().unwrap_or(0),
                                    );
                                    // Resume counting from where the daemon still has bytes.
                                    if channel == 1 {
                                        self.offsets.stdout = to;
                                    } else if channel == 2 {
                                        self.offsets.stderr = to;
                                    }
                                    return Ok(Some(ExecEvent::Gap { channel, from, to }));
                                }
                                // A `start=1` socket whose start failed: the error the POST
                                // would have returned.
                                Some("error") => {
                                    let error = serde_json::from_value(event["error"].clone())
                                        .map_err(|e| {
                                            Error::Invalid(format!("bad error event: {e}"))
                                        })?;
                                    let status = event["status"].as_u64().unwrap_or(400) as u16;
                                    return Err(Error::Api { status, error });
                                }
                                _ => continue,
                            }
                        }
                        _ => continue,
                    }
                }
                Message::Close(_) => return Ok(None),
                _ => continue,
            }
        }
    }

    pub async fn send_stdin(&mut self, data: &[u8]) -> Result<()> {
        let mut frame = Vec::with_capacity(data.len() + 1);
        frame.push(4);
        frame.extend_from_slice(data);
        Ok(self.ws.send(Message::Binary(frame.into())).await?)
    }

    pub async fn close_stdin(&mut self) -> Result<()> {
        self.control(serde_json::json!({"op": "stdin_close"})).await
    }

    pub async fn signal(&mut self, sig: &str) -> Result<()> {
        self.control(serde_json::json!({"op": "signal", "sig": sig}))
            .await
    }

    /// On a `start=1` socket: release the exec at its exit (`{"op":"ack"}`).
    pub async fn ack(&mut self) -> Result<()> {
        self.control(serde_json::json!({"op": "ack"})).await
    }

    async fn control(&mut self, value: serde_json::Value) -> Result<()> {
        let mut frame = vec![5u8];
        frame.extend_from_slice(value.to_string().as_bytes());
        Ok(self.ws.send(Message::Binary(frame.into())).await?)
    }
}

/// Follows one exec to its end across dropped connections.
pub struct ExecFollower {
    daemon: Daemon,
    id: String,
    offsets: Offsets,
    stream: Option<ExecStream>,
    reconnects: u32,
    /// The request, when the exec starts on its stream socket (`exec_run` on a daemon that
    /// serves it). Each connection sends it until a frame shows the exec started.
    start: Option<ExecStartRequest>,
    /// Whether any frame arrived, so the exec has started and reconnects only attach.
    seen: bool,
    exited: bool,
}

/// How long the follower keeps trying to reconnect before it gives up.
const RECONNECT_FOR: Duration = Duration::from_secs(300);

impl ExecFollower {
    pub fn reconnects(&self) -> u32 {
        self.reconnects
    }

    /// The open stream, for sending stdin or signals. Opens one if needed.
    pub async fn stream(&mut self) -> Result<&mut ExecStream> {
        if self.stream.is_none() {
            self.stream = Some(self.connect().await?);
        }
        Ok(self.stream.as_mut().expect("just set"))
    }

    async fn connect(&mut self) -> Result<ExecStream> {
        let deadline = Instant::now() + RECONNECT_FOR;
        let mut delay = Duration::from_millis(250);
        loop {
            let opened = match &self.start {
                Some(request) if !self.seen => {
                    self.daemon.exec_start_stream(request, self.offsets).await
                }
                _ => self.daemon.exec_stream(&self.id, self.offsets).await,
            };
            match opened {
                Ok(stream) => return Ok(stream),
                Err(e) if e.retryable() && Instant::now() + delay < deadline => {
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(5));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// The next event; `Ok(None)` after the exit event.
    pub async fn next(&mut self) -> Result<Option<ExecEvent>> {
        if self.exited {
            return Ok(None);
        }
        let start_deadline = Instant::now() + RETRY_WINDOW;
        let mut start_delay = Duration::from_millis(250);
        loop {
            let stream = self.stream().await?;
            match stream.next().await {
                Ok(Some(event)) => {
                    self.offsets = stream.offsets();
                    self.seen = true;
                    if matches!(event, ExecEvent::Exit(_)) {
                        self.exited = true;
                        // A start socket stays open for the ack.
                        if self.start.is_none() {
                            self.stream = None;
                        }
                    }
                    return Ok(Some(event));
                }
                // Dropped without an exit event: reconnect from where we are.
                Ok(None) | Err(Error::Transport(_)) => {
                    self.stream = None;
                    self.reconnects += 1;
                }
                // A start socket's retryable start error (the exec limit, a suspending VM):
                // send the start again, as the POST would be retried.
                Err(e @ Error::Api { .. })
                    if e.retryable()
                        && self.start.is_some()
                        && Instant::now() + start_delay < start_deadline =>
                {
                    self.stream = None;
                    tokio::time::sleep(jittered(start_delay)).await;
                    start_delay = (start_delay * 2).min(Duration::from_secs(4));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Release the exec after its exit: over the start socket when it is still open (no
    /// request of its own), else with `POST /v1/exec/{id}/ack`.
    pub async fn ack(&mut self) -> Result<()> {
        if let Some(mut stream) = self.stream.take()
            && self.start.is_some()
            && self.exited
            && stream.ack().await.is_ok()
        {
            // The daemon releases on the ack and then closes; wait for that close so the
            // release has happened when this returns.
            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                while let Ok(Some(_)) = stream.next().await {}
            })
            .await;
            return Ok(());
        }
        self.daemon.exec_ack(&self.id).await
    }
}

// ------------------------------------------------------------------------------- tunnel

pub struct Tunnel {
    ws: WsStream,
}

const EOF_FRAME: &str = r#"{"op":"eof"}"#;

impl Tunnel {
    /// Carry `local` over the tunnel until both sides have finished. Returns the bytes sent
    /// and received. A guest-side failure (close 1011) is an error, so the caller can reset
    /// its local connection rather than report a clean end.
    pub async fn relay(self, local: TcpStream) -> Result<(u64, u64)> {
        let (rx, tx) = local.into_split();
        self.relay_io(rx, tx).await
    }

    /// [`Tunnel::relay`] for any reader and writer, for example stdin and stdout when the
    /// tunnel is an ssh `ProxyCommand`.
    pub async fn relay_io<R, W>(self, mut rx: R, mut tx: W) -> Result<(u64, u64)>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        let (mut ws_tx, mut ws_rx) = self.ws.split();
        let mut buf = vec![0u8; 64 * 1024];
        let (mut local_done, mut remote_done) = (false, false);
        let (mut sent, mut received) = (0u64, 0u64);
        loop {
            tokio::select! {
                read = rx.read(&mut buf), if !local_done => match read? {
                    0 => {
                        local_done = true;
                        ws_tx.send(Message::Text(EOF_FRAME.into())).await?;
                    }
                    n => {
                        sent += n as u64;
                        ws_tx.send(Message::Binary(buf[..n].to_vec().into())).await?;
                    }
                },
                message = ws_rx.next() => match message {
                    Some(Ok(Message::Binary(data))) => {
                        received += data.len() as u64;
                        tx.write_all(&data).await?;
                        // A buffered writer (stdout) would otherwise hold the bytes back.
                        tx.flush().await?;
                    }
                    Some(Ok(Message::Text(text))) => {
                        if serde_json::from_str::<serde_json::Value>(text.as_str()).is_ok_and(|v| v["op"] == "eof") && !remote_done {
                            remote_done = true;
                            let _ = tx.shutdown().await;
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        return match frame {
                            Some(f) if u16::from(f.code) != 1000 => Err(Error::Transport(format!("the guest connection failed: {}", f.reason))),
                            _ => Ok((sent, received)),
                        };
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Err(e.into()),
                    None => return Err(Error::Transport("the tunnel closed without a close frame".into())),
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_tls_does_not_depend_on_a_process_wide_provider() {
        // This crate links both rustls providers (aws-lc-rs through the AWS SDK, ring
        // through tungstenite), so `ClientConfig::builder()` would panic here. The explicit
        // config must build.
        let config = tls_config();
        assert!(!config.alpn_protocols.iter().any(|p| p.is_empty()));
        assert!(
            rustls::crypto::CryptoProvider::get_default().is_none(),
            "the SDK installed no global provider"
        );
    }

    #[test]
    fn only_loopback_endpoints_may_use_plain_http() {
        for host in [
            "127.0.0.1:9100",
            "localhost",
            "localhost:1/",
            "[::1]:80",
            "127.0.0.1",
        ] {
            assert!(is_loopback_host(host), "{host}");
        }
        for host in [
            "example.com",
            "127.0.0.1.example.com:80",
            "evil.test/127.0.0.1",
            "10.0.0.1:9100",
            "[2001:db8::1]:80",
            "",
        ] {
            assert!(!is_loopback_host(host), "{host}");
        }
        let client = aws_sdk_lambdamicrovms::Client::from_conf(
            aws_sdk_lambdamicrovms::Config::builder()
                .behavior_version_latest()
                .region(aws_sdk_lambdamicrovms::config::Region::new("us-west-2"))
                .build(),
        );
        let base = |endpoint: &str| Daemon::platform(client.clone(), "m", endpoint).base;
        assert_eq!(base("http://127.0.0.1:9100/"), "http://127.0.0.1:9100");
        assert_eq!(base("https://m.example/"), "https://m.example");
        assert_eq!(base("m.example"), "https://m.example");
    }

    #[test]
    fn query_values_are_percent_encoded_but_keep_slashes() {
        assert_eq!(encode("/tmp/a b&c=d"), "/tmp/a%20b%26c%3Dd");
        assert_eq!(encode("/ok/path-1_2.txt"), "/ok/path-1_2.txt");
    }

    /// What the scripted server does with one connection.
    enum Step {
        /// Answer with this status and body.
        Answer(u16, &'static str),
        /// Read the request and never answer.
        Stall,
        /// Read the request, wait longer than a control attempt may take, then answer 200.
        Slow(&'static str),
        /// Complete a WebSocket upgrade.
        Upgrade,
        /// Read the request and close the connection.
        Drop,
        /// Read the request and answer with bytes that are not HTTP.
        Garbage,
    }

    /// A server on loopback that handles its n-th connection as `steps[n]`, and counts them.
    async fn scripted(steps: Vec<Step>) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = seen.clone();
        tokio::spawn(async move {
            for step in steps {
                let (mut sock, _) = listener.accept().await.unwrap();
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    match step {
                        Step::Upgrade => {
                            let _ws = tokio_tungstenite::accept_async(sock).await.unwrap();
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                        Step::Drop => {
                            let mut buf = [0u8; 4096];
                            let _ = sock.read(&mut buf).await;
                        }
                        Step::Garbage => {
                            let mut buf = [0u8; 4096];
                            let _ = sock.read(&mut buf).await;
                            let _ = sock.write_all(b"\x00\x01 not http\r\n\r\n").await;
                        }
                        Step::Slow(body) => {
                            let mut buf = [0u8; 4096];
                            let _ = sock.read(&mut buf).await;
                            tokio::time::sleep(ATTEMPT_TIMEOUT * 3).await;
                            let reply = format!(
                                "HTTP/1.1 200 X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = sock.write_all(reply.as_bytes()).await;
                        }
                        Step::Stall => {
                            let mut buf = [0u8; 4096];
                            let _ = sock.read(&mut buf).await;
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                        Step::Answer(status, body) => {
                            let mut buf = [0u8; 4096];
                            let _ = sock.read(&mut buf).await;
                            let reply = format!(
                                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = sock.write_all(reply.as_bytes()).await;
                        }
                    }
                });
            }
        });
        (base, seen)
    }

    const HEALTHY: &str = r#"{"proto":1,"daemon":"0.0.1","state":"ready"}"#;

    #[tokio::test]
    async fn the_platforms_429_is_retried_until_the_request_succeeds() {
        let (base, seen) = scripted(vec![
            Step::Answer(429, "Rate limit exceeded"),
            Step::Answer(429, "Rate limit exceeded"),
            Step::Answer(200, HEALTHY),
        ])
        .await;
        let health = Daemon::direct(&base).health().await.unwrap();
        assert_eq!(health.daemon, "0.0.1");
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_stalled_control_request_is_tried_again() {
        let (base, seen) = scripted(vec![Step::Stall, Step::Answer(200, HEALTHY)]).await;
        let started = Instant::now();
        Daemon::direct(&base).health().await.unwrap();
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    const FLUSHED: &str =
        r#"{"generation":"1","written":true,"archive_bytes":1,"sha256":"ab","files":1,"millis":1}"#;
    const HOME: &str = r#"{"home_id":"h","path":"/h","fs":"fs-1","mount_path":"/m","mode":"tar","cap_dropped":false,"skipped_generations":0,"home_bytes":1,"setup_millis":1}"#;

    #[tokio::test]
    async fn a_flush_slower_than_a_control_attempt_is_not_sent_again() {
        let (base, seen) = scripted(vec![
            Step::Slow(FLUSHED),
            Step::Answer(
                409,
                r#"{"code":"E_HOME_CONFLICT","message":"x","retryable":false}"#,
            ),
        ])
        .await;
        let flushed = Daemon::direct(&base).home_flush().await.unwrap();
        assert!(flushed.written);
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_home_setup_slower_than_a_control_attempt_waits_for_its_answer() {
        let (base, seen) = scripted(vec![Step::Slow(HOME), Step::Answer(200, HOME)]).await;
        let spec: HomeSpec = serde_json::from_value(serde_json::json!(
            {"fs": "fs-1", "home_id": "h", "path": "/h"}
        ))
        .unwrap();
        let info = Daemon::direct(&base).home_put(&spec).await.unwrap();
        assert_eq!(info.home_id, "h");
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_signal_whose_outcome_is_unknown_is_not_sent_again() {
        let (base, seen) = scripted(vec![Step::Stall, Step::Answer(200, "{}")]).await;
        let err = Daemon::direct(&base)
            .exec_signal("e1", "TERM")
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Transport(_)), "{err}");
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_port_denied_answer_to_a_websocket_open_is_returned_at_once() {
        let (base, seen) = scripted(vec![
            Step::Answer(
                403,
                r#"{"code":"E_TCP_PORT_DENIED","message":"port 1 is not allowed","retryable":false}"#,
            ),
            Step::Upgrade,
        ])
        .await;
        let err = Daemon::direct(&base)
            .websocket("/v1/tcp?port=1")
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some(lambox_proto::ErrorCode::TcpPortDenied));
        assert!(!err.retryable());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_websocket_refused_with_429_is_opened_on_the_next_attempt() {
        let (base, seen) = scripted(vec![
            Step::Answer(429, "Rate limit exceeded"),
            Step::Upgrade,
        ])
        .await;
        Daemon::direct(&base)
            .websocket("/v1/tcp?port=1")
            .await
            .unwrap();
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_websocket_open_that_fails_in_the_handshake_is_opened_on_the_next_attempt() {
        for first in [Step::Drop, Step::Garbage, Step::Stall] {
            let (base, seen) = scripted(vec![first, Step::Upgrade]).await;
            let started = Instant::now();
            Daemon::direct(&base)
                .websocket("/v1/tcp?port=1")
                .await
                .unwrap();
            assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 2);
            assert!(started.elapsed() < Duration::from_secs(5));
        }
    }

    #[tokio::test]
    async fn a_daemon_answer_to_a_websocket_open_is_returned_at_once() {
        let (base, seen) = scripted(vec![
            Step::Answer(
                502,
                r#"{"code":"E_TCP_CONNECT","message":"nothing listens on 1","retryable":true}"#,
            ),
            Step::Upgrade,
        ])
        .await;
        let err = Daemon::direct(&base)
            .websocket("/v1/tcp?port=1")
            .await
            .unwrap_err();
        assert_eq!(
            err.code(),
            Some(lambox_proto::ErrorCode::TcpConnect),
            "{err}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn a_daemon_429_follows_its_body_and_other_4xx_are_final() {
        let http = |status| Error::Http {
            status,
            body: String::new(),
        };
        assert!(should_retry(&http(429), CONTROL));
        assert!(!should_retry(&http(400), CONTROL));
        assert!(!should_retry(&http(404), CONTROL));
        assert!(should_retry(&Error::Transport("t".into()), CONTROL));
        assert!(!should_retry(&Error::Transport("t".into()), ONCE));
        let jitter = jittered(Duration::from_millis(100));
        assert!(jitter >= Duration::from_millis(100) && jitter <= Duration::from_millis(200));
    }
}
