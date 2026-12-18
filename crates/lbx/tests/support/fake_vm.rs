//! A VM's daemon, in this process: a real `lambox-init` behind a thin wrapper.
//!
//! The wrapper stands in for the platform's proxy (it answers the WebSocket subprotocol the
//! SDK asks for), and in agent mode for what a real image has: a daemon that can fence
//! sessions, and the agent's tools. Sessions need a root daemon with cgroups and BPF, which a
//! test machine lacks, so agent mode accepts session requests without creating one, and runs
//! the shell script a test names for each command the CLI sends, instead of the command.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use serde_json::{Value, json};

/// The script (a `/bin/sh -c` body) to run in place of the command `argv`; `None` runs it as
/// sent.
pub type Script = Arc<dyn Fn(&[String]) -> Option<String> + Send + Sync>;

#[derive(Default)]
pub struct Seen {
    /// Every `PUT /v1/sessions/ID` body, and every `DELETE` as `null`.
    pub sessions: Vec<Value>,
    /// The `/v1/exec` requests as the CLI sent them.
    pub execs: Vec<Value>,
    /// Every request as `METHOD /path` (no query), in order.
    pub requests: Vec<String>,
    /// The `PUT /v1/home` bodies, in a daemon from `start_home`.
    pub homes: Vec<Value>,
}

struct State_ {
    /// Act like a daemon from before `fs-manifest`.
    legacy: bool,
    /// Answer the `/v1/home` routes with fixed bodies: mounting needs a real image.
    home: bool,
    script: Option<Script>,
    seen: Arc<Mutex<Seen>>,
    stall_home: Arc<AtomicBool>,
}

pub struct Vm {
    /// While set, a `/v1/home` request is read and never answered.
    pub stall_home: Arc<AtomicBool>,
    pub port: u16,
    pub seen: Arc<Mutex<Seen>>,
}

impl Vm {
    /// `http://127.0.0.1:PORT`: the endpoint a `GetMicrovm` answer names.
    pub fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn execs(&self) -> Vec<Value> {
        self.seen.lock().unwrap().execs.clone()
    }

    /// The requests so far as `METHOD /path`, optionally only those under `prefix`.
    pub fn requests(&self, prefix: &str) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| {
                r.split_once(' ')
                    .is_some_and(|(_, p)| p.starts_with(prefix))
            })
            .cloned()
            .collect()
    }

    pub fn homes(&self) -> Vec<Value> {
        self.seen.lock().unwrap().homes.clone()
    }

    pub fn sessions(&self) -> Vec<Value> {
        self.seen.lock().unwrap().sessions.clone()
    }
}

/// A started daemon. `script` switches on agent mode.
pub async fn start(script: Option<Script>) -> Vm {
    start_with(script, false, false).await
}

/// A daemon whose `/v1/home` routes answer as if the home mounted: `PUT` and `GET` give a
/// `HomeInfo` for the put spec, `POST /v1/home/flush` a written generation.
pub async fn start_home() -> Vm {
    start_with(None, false, true).await
}

/// A daemon that predates `fs-manifest`: it neither lists the feature nor serves its routes.
pub async fn start_legacy() -> Vm {
    start_with(None, true, false).await
}

async fn start_with(script: Option<Script>, legacy: bool, home: bool) -> Vm {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let shared = Arc::new(lambox_init::state::Shared::new(
        lambox_init::config::Config {
            port,
            ..Default::default()
        },
    ));
    let seen = Arc::new(Mutex::new(Seen::default()));
    let stall_home = Arc::new(AtomicBool::new(false));
    let state = Arc::new(State_ {
        legacy,
        home,
        script,
        seen: seen.clone(),
        stall_home: stall_home.clone(),
    });
    let app = lambox_init::router(shared).layer(middleware::from_fn_with_state(state, wrapper));
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    reqwest::Client::new()
        .post(format!(
            "http://127.0.0.1:{port}/aws/lambda-microvms/runtime/v1/run"
        ))
        .body(json!({"microvmId": "m-1"}).to_string())
        .send()
        .await
        .unwrap();
    Vm {
        stall_home,
        port,
        seen,
    }
}

fn reply(status: StatusCode, body: Value) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn wrapper(State(st): State<Arc<State_>>, req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let wants_subprotocol = req.headers().contains_key("sec-websocket-protocol");
    st.seen
        .lock()
        .unwrap()
        .requests
        .push(format!("{method} {path}"));
    if st.legacy && (path == "/v1/fs/manifest" || path == "/v1/fs/remove") {
        return reply(
            StatusCode::NOT_FOUND,
            json!({"code": "E_NOT_FOUND", "message": "no such route", "retryable": false}),
        );
    }
    let mut req = req;
    if path.starts_with("/v1/home") && st.stall_home.load(Ordering::SeqCst) {
        tokio::time::sleep(std::time::Duration::from_secs(600)).await;
    }
    if st.home && path.starts_with("/v1/home") {
        return fake_home(&st, &method, &path, req).await;
    }
    if let Some(script) = &st.script {
        if let Some(id) = path.strip_prefix("/v1/sessions/")
            && (method == Method::PUT || method == Method::DELETE)
        {
            let body = to_bytes(req.into_body(), 1 << 20).await.unwrap_or_default();
            st.seen
                .lock()
                .unwrap()
                .sessions
                .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
            return reply(
                StatusCode::OK,
                json!({"id": id, "user": "agent", "uid": 1000, "egress": "allow",
                       "cgroup": "/x", "created_at": "2026-01-01T00:00:00Z"}),
            );
        }
        if path == "/v1/exec" && method == Method::POST {
            let (parts, body) = req.into_parts();
            let bytes = to_bytes(body, 1 << 20).await.unwrap_or_default();
            let mut doc: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            st.seen.lock().unwrap().execs.push(doc.clone());
            let argv: Vec<String> = doc["argv"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            if let Some(obj) = doc.as_object_mut() {
                obj.remove("session");
                obj.remove("cwd");
                if let Some(text) = script(&argv) {
                    obj.insert("argv".into(), json!(["/bin/sh", "-c", text]));
                }
            }
            let new = serde_json::to_vec(&doc).unwrap();
            let mut parts = parts;
            parts.headers.remove("content-length");
            req = Request::from_parts(parts, Body::from(new));
        }
    }
    let mut response = next.run(req).await;
    if wants_subprotocol && response.status() == StatusCode::SWITCHING_PROTOCOLS {
        response
            .headers_mut()
            .insert("sec-websocket-protocol", "lambda-microvms".parse().unwrap());
    }
    if (st.script.is_some() || st.legacy) && path == "/v1/health" && response.status().is_success()
    {
        let (mut parts, body) = response.into_parts();
        let bytes = to_bytes(body, 1 << 20).await.unwrap_or_default();
        let mut doc: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if let Some(f) = doc["features"].as_array_mut() {
            f.retain(|v| v != "exec-start-stream" && !(st.legacy && v == "fs-manifest"));
        }
        let new = serde_json::to_vec(&doc).unwrap();
        parts.headers.remove("content-length");
        response = Response::from_parts(parts, Body::from(new));
    }
    response
}

async fn fake_home(st: &State_, method: &Method, path: &str, req: Request) -> Response {
    if path == "/v1/home/flush" {
        return reply(
            StatusCode::OK,
            json!({"generation": "1797500000000", "written": true, "archive_bytes": 2048,
                   "sha256": "ab", "files": 3, "millis": 4}),
        );
    }
    if *method == Method::PUT {
        let body = to_bytes(req.into_body(), 1 << 20).await.unwrap_or_default();
        let spec: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        st.seen.lock().unwrap().homes.push(spec);
    }
    let Some(spec) = st.seen.lock().unwrap().homes.last().cloned() else {
        return reply(
            StatusCode::NOT_FOUND,
            json!({"code": "E_FS_NOT_FOUND", "message": "no home", "retryable": false}),
        );
    };
    reply(
        StatusCode::OK,
        json!({"home_id": spec["home_id"], "path": spec["path"], "fs": spec["fs"],
               "mount_path": "/mnt/lambox-home", "mode": "tar", "cap_dropped": false,
               "skipped_generations": 0, "home_bytes": 5, "setup_millis": 7}),
    )
}
