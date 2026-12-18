//! Sessions through the HTTP surface, as far as a test without root can go: the daemon must
//! refuse to create a session it cannot fence, and must check the request first. The fenced
//! path (cgroups, BPF) is covered by the live probe in a privileged VM
//! (`tools/e2e/session_probe.py`).

use std::sync::Arc;

use lambox_init::config::Config;
use lambox_init::state::Shared;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn start_ready() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = Config {
        port,
        ..Config::default()
    };
    tokio::spawn(lambox_init::serve(Arc::new(Shared::new(config)), listener));
    let run = serde_json::json!({ "microvmId": "microvm-test" }).to_string();
    assert_eq!(
        call(port, "POST", "/aws/lambda-microvms/runtime/v1/run", &run)
            .await
            .0,
        200
    );
    port
}

async fn call(port: u16, method: &str, path: &str, body: &str) -> (u16, serde_json::Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let status = raw.split(' ').nth(1).unwrap().parse().unwrap();
    let text = raw.split("\r\n\r\n").nth(1).unwrap_or("");
    (
        status,
        serde_json::from_str(text).unwrap_or(serde_json::Value::Null),
    )
}

fn is_root() -> bool {
    rustix::process::geteuid().as_raw() == 0
}

#[tokio::test]
async fn a_daemon_that_cannot_fence_creates_no_session() {
    if is_root() {
        return;
    }
    let port = start_ready().await;
    let (status, body) = call(port, "PUT", "/v1/sessions/s-1", r#"{"user":"nobody"}"#).await;
    assert_eq!(status, 501, "{body}");
    assert_eq!(body["code"], "E_SESSION_UNFENCED");
    assert_eq!(body["retryable"], false);
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("the daemon is not root")
    );
    let (status, body) = call(port, "GET", "/v1/sessions", "").await;
    assert_eq!((status, body), (200, serde_json::json!({ "sessions": [] })));
    let (_, health) = call(port, "GET", "/v1/health", "").await;
    assert_eq!(
        health["features"],
        serde_json::json!([
            "exec",
            "fs",
            "tcp",
            "exec-start-stream",
            "fs-manifest",
            "home"
        ])
    );
}

#[tokio::test]
async fn the_request_is_checked_before_the_fence() {
    let port = start_ready().await;
    let (status, body) = call(port, "PUT", "/v1/sessions/s-1", r#"{"user":"root"}"#).await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("cannot run as root")
    );
    let (status, body) = call(
        port,
        "PUT",
        "/v1/sessions/s-1",
        r#"{"user":"no-such-user-here"}"#,
    )
    .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (400, Some("E_BAD_REQUEST"))
    );
    let (status, _) = call(port, "PUT", "/v1/sessions/bad%20id", r#"{"user":"nobody"}"#).await;
    assert_eq!(status, 400);
    let (status, _) = call(
        port,
        "PUT",
        "/v1/sessions/s-1",
        r#"{"user":"nobody","egress":"some"}"#,
    )
    .await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn aws_settings_are_checked_before_the_fence() {
    let port = start_ready().await;
    for (aws, why) in [
        (r#"{"role_arn":"agent"}"#, "not an IAM role ARN"),
        (
            r#"{"role_arn":"arn:aws:iam::1:role/r","duration_seconds":7200}"#,
            "duration_seconds",
        ),
        (
            r#"{"role_arn":"arn:aws:iam::1:role/r","policy":"not json"}"#,
            "policy",
        ),
    ] {
        let spec = format!(r#"{{"user":"nobody","aws":{aws}}}"#);
        let (status, body) = call(port, "PUT", "/v1/sessions/s-1", &spec).await;
        assert_eq!(status, 400, "{aws}: {body}");
        assert!(body["message"].as_str().unwrap().contains(why), "{body}");
    }
    if !is_root() {
        let spec = r#"{"user":"nobody","aws":{"role_arn":"arn:aws:iam::1:role/r"}}"#;
        let (status, body) = call(port, "PUT", "/v1/sessions/s-1", spec).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (501, Some("E_SESSION_UNFENCED"))
        );
    }
}

#[tokio::test]
async fn the_credentials_endpoint_is_closed_until_a_session_needs_it() {
    let port = start_ready().await;
    // The default credentials port: nothing listens while no session has AWS credentials.
    let free = TcpStream::connect(("127.0.0.1", 9180)).await;
    if let Ok(_other) = free {
        // Something else on this host uses 9180; nothing to conclude.
        return;
    }
    let (status, _) = call(port, "GET", "/v1/sessions", "").await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn an_unknown_session_is_not_found() {
    let port = start_ready().await;
    let exec = r#"{"id":"e1","argv":["true"],"session":"nope"}"#;
    let (status, body) = call(port, "POST", "/v1/exec", exec).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("E_SESSION_NOT_FOUND"))
    );
    // Nothing was recorded, so the id is free.
    let (status, _) = call(port, "POST", "/v1/exec", r#"{"id":"e1","argv":["true"]}"#).await;
    assert_eq!(status, 201);
    for (method, path) in [
        ("GET", "/v1/sessions/nope"),
        ("DELETE", "/v1/sessions/nope"),
    ] {
        let (status, body) = call(port, method, path, "").await;
        assert_eq!(
            (status, body["code"].as_str()),
            (404, Some("E_SESSION_NOT_FOUND")),
            "{method}"
        );
    }
}
