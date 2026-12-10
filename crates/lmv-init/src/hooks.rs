//! The platform's lifecycle hooks, and what the daemon does with each
//! (`docs/design/SUPERVISOR-AND-HOOKS.md`, sections 5 and 6).
//!
//! The daemon owns the hook port. For each hook it does its own step and forwards the call to
//! the app when the app has a hook port. Hook routes are reachable by anything that holds a
//! token covering the port, and by any process in the guest (`PLATFORM-FINDINGS.md`, T13 and
//! T23), so out-of-order calls are refused and nothing here trusts a caller's claims.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use lambda_microvm_proto::RunEnvelope;
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpStream;

use crate::config::ReadyMode;
use crate::forward::{ForwardError, Forwarded, forward};
use crate::state::{RunFailure, Shared, ct_eq};
use crate::supervisor;

pub const HOOK_PREFIX: &str = "/aws/lambda-microvms/runtime/v1/";

/// How long one `/ready` poll may take. The platform polls again, and a held-open 503 would
/// end the build.
const READY_POLL: Duration = Duration::from_secs(1);

type Failure = (u16, String);

fn respond(status: u16, text: impl Into<String>) -> Response {
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        text.into(),
    )
        .into_response()
}

pub async fn hook(
    State(shared): State<Arc<Shared>>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    match name.as_str() {
        "ready" => ready(&shared).await,
        "validate" => validate(&shared, &body).await,
        "run" => run(&shared, &body).await,
        "suspend" => suspend(&shared, &body).await,
        "resume" => resume(&shared, &body).await,
        "terminate" => terminate(&shared, &body).await,
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Turn the app's answer to a forwarded hook into success or a failure to report.
/// A 404 means the app does not implement this hook, which is fine for the runtime hooks.
fn judge(result: Result<Forwarded, ForwardError>, missing_is_ok: bool) -> Result<(), Failure> {
    match result {
        Ok(f) if (200..300).contains(&f.status) => Ok(()),
        Ok(f) if f.status == 404 && missing_is_ok => Ok(()),
        Ok(f) => Err((
            f.status,
            String::from_utf8_lossy(&f.body).chars().take(200).collect(),
        )),
        Err(e @ ForwardError::Timeout) => Err((504, e.to_string())),
        Err(e) => Err((502, e.to_string())),
    }
}

/// Forward `name` to the app, if the app has a hook port. No hook port means success.
async fn forward_to_app(
    shared: &Shared,
    name: &str,
    body: &[u8],
    missing_is_ok: bool,
) -> Result<(), Failure> {
    let Some(port) = shared.config.app_hook_port else {
        return Ok(());
    };
    let path = format!("{HOOK_PREFIX}{name}");
    judge(
        forward(port, "POST", &path, body, shared.config.hook_timeout).await,
        missing_is_ok,
    )
}

// ------------------------------------------------------------------------------------ ready

async fn tcp_ready(port: u16) -> bool {
    matches!(
        tokio::time::timeout(READY_POLL, TcpStream::connect(("127.0.0.1", port))).await,
        Ok(Ok(_))
    )
}

async fn ready(shared: &Shared) -> Response {
    if let Some(code) = shared.app_exit_status() {
        return respond(
            500,
            format!("the app exited with status {code} before it was ready"),
        );
    }
    let config = &shared.config;
    let mode = config.effective_ready_mode();

    let hook_answer = |port: u16| async move {
        match forward(
            port,
            "POST",
            &format!("{HOOK_PREFIX}ready"),
            b"",
            READY_POLL,
        )
        .await
        {
            Ok(f) => (f.status, String::from_utf8_lossy(&f.body).into_owned()),
            // The app is not listening yet: not ready, and the platform polls again.
            Err(e) => (503, e.to_string()),
        }
    };

    match mode {
        ReadyMode::None | ReadyMode::Auto => respond(200, "ready"),
        ReadyMode::Tcp => match config.ready_tcp_port {
            Some(port) if tcp_ready(port).await => respond(200, "ready"),
            Some(port) => respond(
                503,
                format!("nothing accepts connections on port {port} yet"),
            ),
            None => respond(500, "LMV_INIT_READY_MODE=tcp needs LMV_INIT_READY_TCP_PORT"),
        },
        ReadyMode::Hook => match config.app_hook_port {
            Some(port) => {
                let (status, text) = hook_answer(port).await;
                respond(status, text)
            }
            None => respond(500, "LMV_INIT_READY_MODE=hook needs LMV_INIT_APP_HOOK_PORT"),
        },
        ReadyMode::All => match (config.app_hook_port, config.ready_tcp_port) {
            (Some(hook_port), Some(tcp_port)) => {
                if !tcp_ready(tcp_port).await {
                    return respond(
                        503,
                        format!("nothing accepts connections on port {tcp_port} yet"),
                    );
                }
                let (status, text) = hook_answer(hook_port).await;
                respond(status, text)
            }
            _ => respond(
                500,
                "LMV_INIT_READY_MODE=all needs both LMV_INIT_APP_HOOK_PORT and LMV_INIT_READY_TCP_PORT",
            ),
        },
    }
}

async fn validate(shared: &Shared, body: &[u8]) -> Response {
    if let Some(code) = shared.app_exit_status() {
        return respond(500, format!("the app exited with status {code}"));
    }
    // A build hook that does nothing is a mistake the build should surface, so a 404 from the
    // app is a failure here.
    match forward_to_app(shared, "validate", body, false).await {
        Ok(()) => respond(200, "valid"),
        Err((status, why)) => respond(status, why),
    }
}

// ----------------------------------------------------------------------------------- run

#[derive(Deserialize)]
struct PlatformRunBody {
    #[serde(rename = "microvmId")]
    microvm_id: Option<String>,
    #[serde(rename = "runHookPayload")]
    run_hook_payload: Option<String>,
}

fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

async fn run(shared: &Shared, body: &[u8]) -> Response {
    let Ok(platform) = serde_json::from_slice::<PlatformRunBody>(body) else {
        return respond(400, "the run hook body is not the platform's JSON");
    };
    let Some(payload) = platform.run_hook_payload else {
        return respond(
            400,
            "no runHookPayload: start this VM with lmv or an SDK, which send the bootstrap envelope",
        );
    };
    let Ok(envelope) = serde_json::from_str::<RunEnvelope>(&payload) else {
        return respond(400, "runHookPayload is not a bootstrap envelope");
    };
    if envelope.v != 1 || !is_sha256_hex(&envelope.token_sha256) {
        return respond(
            400,
            "unsupported bootstrap envelope: expected v 1 and a lowercase hex SHA-256",
        );
    }

    // One /run at a time. A replay waits here for the first call's result.
    let _gate = shared.run_gate.lock().await;
    {
        let mut boot = shared.boot.lock().expect("boot lock");
        match &boot.token_sha256 {
            Some(existing) if !ct_eq(existing, &envelope.token_sha256) => {
                return respond(409, "this VM is already bootstrapped with another token");
            }
            Some(_) => {
                if let Some(failure) = &boot.failed {
                    return respond(failure.status, failure.message.clone());
                }
                return respond(200, "ok");
            }
            None => {
                boot.token_sha256 = Some(envelope.token_sha256.clone());
                boot.exec_max = envelope.limits.as_ref().and_then(|l| l.exec_max);
                boot.microvm_id = platform.microvm_id.clone();
            }
        }
    }

    // The app's own /run gets the platform's body shape with the customer's payload in it.
    let mut forwarded = serde_json::Map::new();
    if let Some(id) = &platform.microvm_id {
        forwarded.insert("microvmId".into(), json!(id));
    }
    if let Some(app) = &envelope.app {
        forwarded.insert("runHookPayload".into(), json!(app));
    }
    let forwarded_body = serde_json::Value::Object(forwarded).to_string();

    let outcome = forward_to_app(shared, "run", forwarded_body.as_bytes(), true).await;
    let mut boot = shared.boot.lock().expect("boot lock");
    match outcome {
        Ok(()) => {
            boot.ready = true;
            respond(200, "ok")
        }
        Err((status, message)) => {
            boot.failed = Some(RunFailure {
                status,
                message: message.clone(),
            });
            respond(status, message)
        }
    }
}

// ------------------------------------------------------------------ suspend, resume, terminate

async fn suspend(shared: &Shared, body: &[u8]) -> Response {
    if !shared.is_ready() {
        return respond(409, "suspend before the VM was bootstrapped");
    }
    // The app flushes first, then the daemon stops taking new work.
    if let Err((status, why)) = forward_to_app(shared, "suspend", body, true).await {
        return respond(status, why);
    }
    shared.lifecycle.lock().expect("lifecycle lock").suspended = true;
    respond(200, "ok")
}

async fn resume(shared: &Shared, body: &[u8]) -> Response {
    {
        let mut lifecycle = shared.lifecycle.lock().expect("lifecycle lock");
        if !lifecycle.suspended {
            return respond(409, "resume without a suspend");
        }
        // The cheap daemon work comes first: after an auto-resume, requests can arrive before
        // this hook returns (PLATFORM-FINDINGS.md, T12).
        lifecycle.suspended = false;
        lifecycle.resumed = true;
    }
    match forward_to_app(shared, "resume", body, true).await {
        Ok(()) => respond(200, "ok"),
        Err((status, why)) => respond(status, why),
    }
}

async fn terminate(shared: &Shared, body: &[u8]) -> Response {
    if !shared.is_ready() {
        return respond(409, "terminate before the VM was bootstrapped");
    }
    shared.lifecycle.lock().expect("lifecycle lock").terminating = true;
    let outcome = forward_to_app(shared, "terminate", body, true).await;
    supervisor::terminate_app_group(shared);
    shared.execs.signal_all(rustix::process::Signal::TERM);
    match outcome {
        Ok(()) => respond(200, "ok"),
        Err((status, why)) => respond(status, why),
    }
}
