//! `lmv-init`: the in-guest daemon (`docs/design/SUPERVISOR-AND-HOOKS.md`).
//!
//! It is the container's main process: it starts the image's `CMD` as the app, owns the
//! platform's hook port, and serves the control API (`docs/design/PROTOCOL-DRAFT.md`): health
//! and ping, exec (`exec`), files (`fs`, `tarx`) and TCP tunnels (`tcp`).

pub mod config;
pub mod exec;
pub mod forward;
pub mod fs;
pub mod hooks;
pub mod reaper;
pub mod ring;
pub mod state;
pub mod supervisor;
pub mod tarx;
pub mod tcp;
pub mod users;

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use lambda_microvm_proto::{ApiError, DaemonState, ErrorCode, Health, PROTO_VERSION};
use tokio::net::TcpListener;

use crate::config::{Config, ENV_PREFIX, OnChildExit};
use crate::reaper::Reaper;
use crate::state::{Shared, TokenCheck};

pub const FEATURES: &[&str] = &["exec", "fs", "tcp"];

pub fn version_line() -> String {
    format!(
        "lmv-init {} (protocol {PROTO_VERSION})",
        env!("CARGO_PKG_VERSION")
    )
}

pub(crate) fn api_error(
    status: StatusCode,
    code: ErrorCode,
    message: &str,
    retryable: bool,
) -> Response {
    (
        status,
        Json(ApiError {
            code,
            message: message.into(),
            retryable,
        }),
    )
        .into_response()
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

/// Every `/v1/*` route except health needs the bearer token. Before the first `/run` there is
/// no token to check, so those routes answer 503 rather than 401.
async fn require_token(
    State(shared): State<Arc<Shared>>,
    request: Request,
    next: Next,
) -> Response {
    let presented = bearer(request.headers()).unwrap_or("");
    match shared.check_token(presented) {
        TokenCheck::NotBootstrapped => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::NotReady,
            "this VM has not been started by lmv or an SDK yet",
            true,
        ),
        TokenCheck::Invalid => api_error(
            StatusCode::UNAUTHORIZED,
            ErrorCode::Unauthorized,
            "missing or wrong bearer token",
            false,
        ),
        TokenCheck::Valid => next.run(request).await,
    }
}

async fn health(State(shared): State<Arc<Shared>>) -> Json<Health> {
    let ready = shared.is_ready();
    let resumed = shared.lifecycle.lock().expect("lifecycle lock").resumed;
    Json(Health {
        proto: PROTO_VERSION,
        daemon: env!("CARGO_PKG_VERSION").into(),
        state: if ready {
            DaemonState::Ready
        } else {
            DaemonState::Waiting
        },
        resumed,
        features: FEATURES.iter().map(|f| (*f).to_string()).collect(),
        app_exited: shared.app_exit_status(),
    })
}

async fn ping() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "ok": true }))
}

pub fn router(shared: Arc<Shared>) -> Router {
    let authed = Router::new()
        .route("/v1/ping", get(ping))
        .route("/v1/exec", post(exec::start).get(exec::list))
        .route("/v1/exec/{id}", get(exec::get))
        .route("/v1/exec/{id}/stream", get(exec::stream))
        .route("/v1/exec/{id}/signal", post(exec::signal))
        .route("/v1/exec/{id}/kill", post(exec::kill))
        .route("/v1/exec/{id}/ack", post(exec::ack))
        .route("/v1/fs/stat", get(fs::stat))
        .route("/v1/fs/file", get(fs::download).put(fs::upload))
        .route("/v1/fs/tar", get(fs::tar_download).put(fs::tar_upload))
        .route("/v1/tcp", get(tcp::open))
        .route_layer(middleware::from_fn_with_state(
            shared.clone(),
            require_token,
        ));
    Router::new()
        .route("/v1/health", get(health))
        .route(
            &format!("{}{{name}}", hooks::HOOK_PREFIX),
            post(hooks::hook),
        )
        .merge(authed)
        .fallback(any(|| async { StatusCode::NOT_FOUND }))
        .with_state(shared)
}

/// Serve on `listener` until the process ends.
pub async fn serve(shared: Arc<Shared>, listener: TcpListener) -> std::io::Result<()> {
    axum::serve(listener, router(shared)).await
}

/// Entry point for the binary. Returns the process exit status.
pub async fn run(args: Vec<String>) -> i32 {
    let config = match Config::from_lookup(
        |name| std::env::var(format!("{ENV_PREFIX}{name}")).ok(),
        &args,
    ) {
        Ok(c) => c,
        Err(message) => {
            eprintln!("lmv-init: {message}");
            return 2;
        }
    };
    let listener = match TcpListener::bind((config.bind.as_str(), config.port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!(
                "lmv-init: cannot listen on {}:{}: {e}",
                config.bind, config.port
            );
            return 2;
        }
    };
    let on_exit = config.on_child_exit;
    let shared = Arc::new(Shared::new(config));
    // Start the reaper before any child exists, so orphans are collected from the start.
    let _ = Reaper::global();

    let app = match supervisor::start_app(&shared) {
        Ok(app) => app,
        Err(message) => {
            eprintln!("lmv-init: {message}");
            return 127;
        }
    };
    eprintln!(
        "lmv-init: listening on {}:{}",
        shared.config.bind, shared.config.port
    );

    let server = tokio::spawn(serve(shared.clone(), listener));
    let Some(app) = app else {
        // A sandbox with no app: serve until the platform ends the VM.
        let _ = server.await;
        return 1;
    };

    let info = app.exit.await.ok();
    let status = info.map_or(1, |i| i.shell_status());
    shared.app.lock().expect("app lock").exited = Some(status);
    eprintln!("lmv-init: the app exited with status {status}");
    match on_exit {
        OnChildExit::Exit => status,
        OnChildExit::Keep => {
            let _ = server.await;
            status
        }
    }
}
