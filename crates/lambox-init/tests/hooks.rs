//! The platform's lifecycle hooks against a stand-in app hook server and stand-in readiness ports.

use std::sync::Arc;
use std::time::Duration;

use lambox_init::config::{Config, ReadyMode};
use lambox_init::state::Shared;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PREFIX: &str = "/aws/lambda-microvms/runtime/v1/";

async fn start(config: Config) -> (u16, Arc<Shared>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let shared = Arc::new(Shared::new(Config { port, ..config }));
    tokio::spawn(lambox_init::serve(shared.clone(), listener));
    (port, shared)
}

async fn call(port: u16, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let status = raw.split(' ').nth(1).unwrap().parse().unwrap();
    let body = raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body)
}

async fn hook(port: u16, name: &str) -> (u16, String) {
    call(port, &format!("{PREFIX}{name}"), r#"{"microvmId":"m"}"#).await
}

/// A stand-in app hook server: it answers every request with `status` and `text`, and ends
/// each connection after one request.
async fn app_hooks(status: u16, text: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let _ = s.read(&mut buf).await;
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
                let _ = s.write_all(reply.as_bytes()).await;
            });
        }
    });
    port
}

/// A port that accepts connections and nothing else.
async fn open_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            if let Ok((s, _)) = listener.accept().await {
                held.push(s);
            }
        }
    });
    port
}

/// A port nothing listens on.
async fn closed_port() -> u16 {
    // Bound but never listening, kept for the life of the test process: connecting is refused,
    // and no other test can be handed the port.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    std::mem::forget(socket);
    port
}

async fn ready_daemon(config: Config) -> (u16, Arc<Shared>) {
    let (port, shared) = start(config).await;
    assert_eq!(hook(port, "run").await.0, 200);
    (port, shared)
}

#[tokio::test]
async fn an_unknown_hook_is_404() {
    let (port, _) = start(Config::default()).await;
    assert_eq!(hook(port, "bogus").await.0, 404);
}

#[tokio::test]
async fn ready_fails_once_the_app_has_exited() {
    let (port, shared) = start(Config::default()).await;
    shared.app.lock().unwrap().exited = Some(7);
    let (status, body) = hook(port, "ready").await;
    assert_eq!(status, 500);
    assert!(body.contains("status 7"), "{body}");
    let (status, body) = hook(port, "validate").await;
    assert_eq!(status, 500);
    assert!(body.contains("status 7"), "{body}");
}

#[tokio::test]
async fn tcp_ready_follows_the_port() {
    let open = open_port().await;
    let (port, _) = start(Config {
        ready_mode: ReadyMode::Tcp,
        ready_tcp_port: Some(open),
        ..Config::default()
    })
    .await;
    assert_eq!(hook(port, "ready").await, (200, "ready".to_string()));

    let closed = closed_port().await;
    let (port, _) = start(Config {
        ready_mode: ReadyMode::Tcp,
        ready_tcp_port: Some(closed),
        ..Config::default()
    })
    .await;
    let (status, body) = hook(port, "ready").await;
    assert_eq!(status, 503);
    assert!(body.contains(&closed.to_string()), "{body}");
}

#[tokio::test]
async fn tcp_ready_without_a_port_is_a_setup_error() {
    let (port, _) = start(Config {
        ready_mode: ReadyMode::Tcp,
        ..Config::default()
    })
    .await;
    let (status, body) = hook(port, "ready").await;
    assert_eq!(status, 500);
    assert!(body.contains("READY_TCP_PORT"), "{body}");
}

#[tokio::test]
async fn hook_ready_relays_the_apps_answer() {
    let app = app_hooks(200, "up").await;
    let (port, _) = start(Config {
        ready_mode: ReadyMode::Hook,
        app_hook_port: Some(app),
        ..Config::default()
    })
    .await;
    assert_eq!(hook(port, "ready").await, (200, "up".to_string()));

    let app = app_hooks(503, "warming").await;
    let (port, _) = start(Config {
        ready_mode: ReadyMode::Hook,
        app_hook_port: Some(app),
        ..Config::default()
    })
    .await;
    assert_eq!(hook(port, "ready").await, (503, "warming".to_string()));
}

#[tokio::test]
async fn hook_ready_with_an_unreachable_app_is_503() {
    let (port, _) = start(Config {
        ready_mode: ReadyMode::Hook,
        app_hook_port: Some(closed_port().await),
        ..Config::default()
    })
    .await;
    assert_eq!(hook(port, "ready").await.0, 503);
}

#[tokio::test]
async fn hook_ready_without_a_port_is_a_setup_error() {
    let (port, _) = start(Config {
        ready_mode: ReadyMode::Hook,
        ..Config::default()
    })
    .await;
    let (status, body) = hook(port, "ready").await;
    assert_eq!(status, 500);
    assert!(body.contains("APP_HOOK_PORT"), "{body}");
}

#[tokio::test]
async fn all_ready_needs_both_ports_to_answer() {
    let app = app_hooks(200, "up").await;
    let open = open_port().await;
    let (port, _) = start(Config {
        ready_mode: ReadyMode::All,
        app_hook_port: Some(app),
        ready_tcp_port: Some(open),
        ..Config::default()
    })
    .await;
    assert_eq!(hook(port, "ready").await, (200, "up".to_string()));

    let (port, _) = start(Config {
        ready_mode: ReadyMode::All,
        app_hook_port: Some(app),
        ready_tcp_port: Some(closed_port().await),
        ..Config::default()
    })
    .await;
    assert_eq!(hook(port, "ready").await.0, 503);

    let (port, _) = start(Config {
        ready_mode: ReadyMode::All,
        app_hook_port: Some(app),
        ..Config::default()
    })
    .await;
    let (status, body) = hook(port, "ready").await;
    assert_eq!(status, 500);
    assert!(body.contains("both"), "{body}");
}

#[tokio::test]
async fn validate_passes_the_apps_verdict_through() {
    let (port, _) = start(Config::default()).await;
    assert_eq!(hook(port, "validate").await, (200, "valid".to_string()));

    let app = app_hooks(200, "").await;
    let (port, _) = start(Config {
        app_hook_port: Some(app),
        ..Config::default()
    })
    .await;
    assert_eq!(hook(port, "validate").await.0, 200);

    // An app with no validate hook fails the build step: a hook that does nothing is a mistake.
    let app = app_hooks(404, "no such hook").await;
    let (port, _) = start(Config {
        app_hook_port: Some(app),
        ..Config::default()
    })
    .await;
    assert_eq!(
        hook(port, "validate").await,
        (404, "no such hook".to_string())
    );

    let app = app_hooks(422, "bad config").await;
    let (port, _) = start(Config {
        app_hook_port: Some(app),
        ..Config::default()
    })
    .await;
    assert_eq!(
        hook(port, "validate").await,
        (422, "bad config".to_string())
    );
}

#[tokio::test]
async fn an_app_that_cannot_be_reached_is_a_502() {
    let (port, _) = start(Config {
        app_hook_port: Some(closed_port().await),
        ..Config::default()
    })
    .await;
    assert_eq!(hook(port, "validate").await.0, 502);
}

#[tokio::test]
async fn an_app_that_never_answers_is_a_504() {
    let silent = open_port().await;
    let (port, _) = start(Config {
        app_hook_port: Some(silent),
        hook_timeout: Duration::from_millis(200),
        ..Config::default()
    })
    .await;
    assert_eq!(hook(port, "validate").await.0, 504);
}

#[tokio::test]
async fn a_long_failure_message_is_cut_to_200_characters() {
    let app = app_hooks(500, Box::leak("x".repeat(500).into_boxed_str())).await;
    let (port, _) = start(Config {
        app_hook_port: Some(app),
        ..Config::default()
    })
    .await;
    let (status, body) = hook(port, "validate").await;
    assert_eq!(status, 500);
    assert_eq!(body.len(), 200);
}

#[tokio::test]
async fn a_failed_run_is_replayed_with_the_same_failure() {
    let app = app_hooks(500, "boot failed").await;
    let (port, shared) = start(Config {
        app_hook_port: Some(app),
        ..Config::default()
    })
    .await;
    assert_eq!(hook(port, "run").await, (500, "boot failed".to_string()));
    assert_eq!(hook(port, "run").await, (500, "boot failed".to_string()));
    assert!(!shared.is_ready());
    assert_eq!(shared.boot.lock().unwrap().microvm_id.as_deref(), Some("m"));
}

#[tokio::test]
async fn an_app_without_run_or_lifecycle_hooks_is_fine() {
    // 404 means "not implemented", which is fine for run, suspend, resume and terminate.
    let app = app_hooks(404, "").await;
    let (port, shared) = ready_daemon(Config {
        app_hook_port: Some(app),
        ..Config::default()
    })
    .await;
    assert_eq!(hook(port, "suspend").await.0, 200);
    assert!(shared.lifecycle.lock().unwrap().suspended);
    assert_eq!(hook(port, "resume").await.0, 200);
    assert_eq!(hook(port, "terminate").await.0, 200);
    assert!(shared.lifecycle.lock().unwrap().terminating);
}

#[tokio::test]
async fn a_failing_suspend_leaves_the_vm_running() {
    let failing = app_hooks(500, "flush failed").await;
    let (port, shared) = start(Config {
        app_hook_port: Some(failing),
        ..Config::default()
    })
    .await;
    shared.boot.lock().unwrap().ready = true;
    assert_eq!(
        hook(port, "suspend").await,
        (500, "flush failed".to_string())
    );
    assert!(!shared.lifecycle.lock().unwrap().suspended);
}

#[tokio::test]
async fn a_failing_resume_and_terminate_report_the_apps_status() {
    let failing = app_hooks(500, "nope").await;
    let (port, shared) = start(Config {
        app_hook_port: Some(failing),
        ..Config::default()
    })
    .await;
    {
        shared.boot.lock().unwrap().ready = true;
        shared.lifecycle.lock().unwrap().suspended = true;
    }
    assert_eq!(hook(port, "resume").await, (500, "nope".to_string()));
    assert_eq!(hook(port, "terminate").await, (500, "nope".to_string()));
    assert!(shared.lifecycle.lock().unwrap().terminating);
}
