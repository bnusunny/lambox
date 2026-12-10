//! Drives the daemon's HTTP surface over a real socket, with raw HTTP so the tests need no
//! client library.

use std::sync::Arc;

use lmv_init::config::Config;
use lmv_init::state::{Shared, sha256_hex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn start() -> (u16, Arc<Shared>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let shared = Arc::new(Shared::new(Config::default()));
    tokio::spawn(lmv_init::serve(shared.clone(), listener));
    (port, shared)
}

/// Send one request and return the status and body.
async fn call(
    port: u16,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: &str,
) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let auth = auth
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let status = raw.split(' ').nth(1).unwrap().parse().unwrap();
    let body = raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body)
}

fn run_body(token: &str) -> String {
    let envelope = format!(
        r#"{{"v":1,"token_sha256":"{}"}}"#,
        sha256_hex(token.as_bytes())
    );
    serde_json::json!({ "microvmId": "microvm-test", "runHookPayload": envelope }).to_string()
}

const RUN: &str = "/aws/lambda-microvms/runtime/v1/run";

#[tokio::test]
async fn health_needs_no_token_and_reports_waiting_before_bootstrap() {
    let (port, _) = start().await;
    let (status, body) = call(port, "GET", "/v1/health", None, "").await;
    assert_eq!(status, 200);
    let health: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(health["state"], "waiting");
    assert_eq!(health["proto"], 1);
    assert!(health.get("app_exited").is_none());
}

#[tokio::test]
async fn authenticated_routes_answer_503_before_bootstrap() {
    let (port, _) = start().await;
    let (status, body) = call(port, "GET", "/v1/ping", Some("anything"), "").await;
    assert_eq!(status, 503);
    assert!(body.contains("E_NOT_READY"));
}

#[tokio::test]
async fn run_installs_the_token_then_ping_checks_it() {
    let (port, _) = start().await;
    assert_eq!(
        call(port, "POST", RUN, None, &run_body("s3cret")).await.0,
        200
    );

    let (status, body) = call(port, "GET", "/v1/ping", Some("s3cret"), "").await;
    assert_eq!((status, body.as_str()), (200, r#"{"ok":true}"#));

    let (status, body) = call(port, "GET", "/v1/ping", Some("wrong"), "").await;
    assert_eq!(status, 401);
    assert!(body.contains("E_UNAUTHORIZED"));
    assert_eq!(call(port, "GET", "/v1/ping", None, "").await.0, 401);

    let (_, body) = call(port, "GET", "/v1/health", None, "").await;
    assert!(body.contains(r#""state":"ready""#));
}

#[tokio::test]
async fn a_replayed_run_is_accepted_and_a_different_token_is_refused() {
    let (port, _) = start().await;
    assert_eq!(call(port, "POST", RUN, None, &run_body("one")).await.0, 200);
    assert_eq!(call(port, "POST", RUN, None, &run_body("one")).await.0, 200);
    assert_eq!(call(port, "POST", RUN, None, &run_body("two")).await.0, 409);
    // The first token still works.
    assert_eq!(call(port, "GET", "/v1/ping", Some("one"), "").await.0, 200);
    assert_eq!(call(port, "GET", "/v1/ping", Some("two"), "").await.0, 401);
}

#[tokio::test]
async fn a_run_without_the_bootstrap_envelope_is_a_400() {
    let (port, _) = start().await;
    assert_eq!(call(port, "POST", RUN, None, "{}").await.0, 400);
    assert_eq!(
        call(port, "POST", RUN, None, r#"{"runHookPayload":"not json"}"#)
            .await
            .0,
        400
    );
    let bad =
        serde_json::json!({ "runHookPayload": r#"{"v":1,"token_sha256":"ABC"}"# }).to_string();
    assert_eq!(call(port, "POST", RUN, None, &bad).await.0, 400);
}

#[tokio::test]
async fn out_of_order_lifecycle_hooks_are_refused() {
    let (port, _) = start().await;
    let hook = |name: &str| format!("/aws/lambda-microvms/runtime/v1/{name}");
    assert_eq!(
        call(port, "POST", &hook("suspend"), None, "{}").await.0,
        409
    );
    assert_eq!(call(port, "POST", &hook("resume"), None, "{}").await.0, 409);
    assert_eq!(
        call(port, "POST", &hook("terminate"), None, "{}").await.0,
        409
    );

    assert_eq!(call(port, "POST", RUN, None, &run_body("t")).await.0, 200);
    assert_eq!(
        call(port, "POST", &hook("suspend"), None, "{}").await.0,
        200
    );
    assert_eq!(call(port, "POST", &hook("resume"), None, "{}").await.0, 200);
    let (_, body) = call(port, "GET", "/v1/health", None, "").await;
    assert!(body.contains(r#""resumed":true"#));
    assert_eq!(call(port, "POST", &hook("ready"), None, "").await.0, 200);
}

#[tokio::test]
async fn unknown_routes_are_404() {
    let (port, _) = start().await;
    assert_eq!(call(port, "GET", "/nope", None, "").await.0, 404);
}
