//! Drives the daemon's HTTP surface over a real socket, with raw HTTP so the tests need no
//! client library.

use std::sync::Arc;

use lambox_init::config::Config;
use lambox_init::state::Shared;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn start_with(config: Config) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = Config { port, ..config };
    tokio::spawn(lambox_init::serve(Arc::new(Shared::new(config)), listener));
    port
}

async fn start() -> u16 {
    start_with(Config::default()).await
}

/// Send one request and return the status and body.
async fn call(port: u16, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let status = raw.split(' ').nth(1).unwrap().parse().unwrap();
    let body = raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body)
}

fn run_body(payload: Option<&str>) -> String {
    match payload {
        Some(p) => {
            serde_json::json!({ "microvmId": "microvm-test", "runHookPayload": p }).to_string()
        }
        None => serde_json::json!({ "microvmId": "microvm-test" }).to_string(),
    }
}

const RUN: &str = "/aws/lambda-microvms/runtime/v1/run";

#[tokio::test]
async fn health_reports_waiting_before_the_run_hook() {
    let port = start().await;
    let (status, body) = call(port, "GET", "/v1/health", "").await;
    assert_eq!(status, 200);
    let health: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(health["state"], "waiting");
    assert_eq!(health["proto"], 1);
    assert!(health.get("app_exited").is_none());
}

#[tokio::test]
async fn api_routes_answer_503_before_the_run_hook() {
    let port = start().await;
    let (status, body) = call(port, "GET", "/v1/ping", "").await;
    assert_eq!(status, 503);
    assert!(body.contains("E_NOT_READY"));
}

#[tokio::test]
async fn after_the_run_hook_the_api_needs_no_token() {
    let port = start().await;
    assert_eq!(
        call(port, "POST", RUN, &run_body(Some("anything the app wants")))
            .await
            .0,
        200
    );
    let (status, body) = call(port, "GET", "/v1/ping", "").await;
    assert_eq!((status, body.as_str()), (200, r#"{"ok":true}"#));
    let (_, body) = call(port, "GET", "/v1/health", "").await;
    assert!(body.contains(r#""state":"ready""#));
}

#[tokio::test]
async fn a_caller_the_peer_check_cannot_place_is_refused() {
    // The daemon looks callers up by its configured port. Here the configured port is not
    // the one it listens on, so no caller can be found in /proc/net/tcp: every API call must
    // fail closed. Health and hooks stay open.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = Config {
        port: port.wrapping_add(1).max(1),
        ..Config::default()
    };
    tokio::spawn(lambox_init::serve(Arc::new(Shared::new(config)), listener));
    assert_eq!(call(port, "POST", RUN, &run_body(None)).await.0, 200);
    let (status, body) = call(port, "GET", "/v1/ping", "").await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("E_FORBIDDEN_PEER"), "{body}");
    assert_eq!(call(port, "GET", "/v1/health", "").await.0, 200);
}

#[tokio::test]
async fn any_payload_or_none_starts_the_vm() {
    for body in [
        run_body(None),
        run_body(Some("")),
        run_body(Some(r#"{"tenant":7}"#)),
        "{}".to_string(),
    ] {
        let port = start().await;
        assert_eq!(call(port, "POST", RUN, &body).await.0, 200, "{body}");
    }
    let port = start().await;
    assert_eq!(call(port, "POST", RUN, "not json").await.0, 400);
}

#[tokio::test]
async fn the_app_gets_the_run_body_unchanged_and_only_once() {
    // A stand-in app hook server that records every request body.
    let app = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_port = app.local_addr().unwrap().port();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = app.accept().await.unwrap();
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = s.read(&mut buf).await.unwrap();
                let text = String::from_utf8_lossy(&buf[..n]).to_string();
                let _ = tx.send(text.split("\r\n\r\n").nth(1).unwrap_or("").to_string());
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            });
        }
    });
    let port = start_with(Config {
        app_hook_port: Some(app_port),
        ..Config::default()
    })
    .await;
    let body = run_body(Some(r#"{"tenant":"t-42"}"#));
    assert_eq!(call(port, "POST", RUN, &body).await.0, 200);
    assert_eq!(rx.recv().await.unwrap(), body);
    // A second /run (a platform retry, or a caller with a token for the hook port) replays
    // the first result without reaching the app again.
    assert_eq!(
        call(port, "POST", RUN, &run_body(Some("other"))).await.0,
        200
    );
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(rx.try_recv().is_err(), "the app saw a second /run");
}

#[tokio::test]
async fn out_of_order_lifecycle_hooks_are_refused() {
    let port = start().await;
    let hook = |name: &str| format!("/aws/lambda-microvms/runtime/v1/{name}");
    assert_eq!(call(port, "POST", &hook("suspend"), "{}").await.0, 409);
    assert_eq!(call(port, "POST", &hook("resume"), "{}").await.0, 409);
    assert_eq!(call(port, "POST", &hook("terminate"), "{}").await.0, 409);

    assert_eq!(call(port, "POST", RUN, &run_body(None)).await.0, 200);
    assert_eq!(call(port, "POST", &hook("suspend"), "{}").await.0, 200);
    assert_eq!(call(port, "POST", &hook("resume"), "{}").await.0, 200);
    let (_, body) = call(port, "GET", "/v1/health", "").await;
    assert!(body.contains(r#""resumed":true"#));
    assert_eq!(call(port, "POST", &hook("ready"), "").await.0, 200);
}

#[tokio::test]
async fn unknown_routes_are_404() {
    let port = start().await;
    assert_eq!(call(port, "GET", "/nope", "").await.0, 404);
}

#[tokio::test]
async fn a_server_that_cannot_name_its_callers_refuses_the_api() {
    // Served without connection info, as a router mounted behind something else would be.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let shared = Arc::new(Shared::new(Config {
        port,
        ..Config::default()
    }));
    tokio::spawn(async move {
        let _ = axum::serve(listener, lambox_init::router(shared)).await;
    });
    assert_eq!(call(port, "POST", RUN, &run_body(None)).await.0, 200);
    let (status, body) = call(port, "GET", "/v1/ping", "").await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("address is unknown"), "{body}");
}
