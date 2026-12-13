//! A daemon reached through the platform endpoint: the proxy token is minted by
//! `CreateMicrovmAuthToken`, cached, and replaced when the proxy refuses it. The platform
//! itself is a local stand-in, and the daemon behind it is a real `lambox-init`.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use lambox::Error;
use serde_json::json;
use support::*;

const API: &str = "/2025-09-09";

const HEALTHY: &str = r#"{"proto":1,"daemon":"0.0.1","state":"ready"}"#;

/// The control plane: `GetMicrovm` pointing at `endpoint`, and a token endpoint that hands out
/// `tok-1`, `tok-2`, ... (or an answer with no proxy token when `no_token`).
fn control_plane(endpoint: String, no_token: bool) -> Stub {
    let minted = Arc::new(AtomicUsize::new(0));
    Stub::start(move |req| {
        if req.path == format!("{API}/microvms/m-1") {
            Resp::ok(vm("m-1", "RUNNING", &endpoint))
        } else if req.path == format!("{API}/microvms/m-1/auth-token") {
            let n = minted.fetch_add(1, Ordering::SeqCst) + 1;
            if no_token {
                Resp::ok(json!({"authToken": {"other": "x"}}))
            } else {
                Resp::ok(json!({"authToken": {"X-aws-proxy-auth": format!("tok-{n}")}}))
            }
        } else {
            Resp::error(404, "ResourceNotFoundException", &req.path)
        }
    })
}

#[tokio::test]
async fn the_proxy_token_is_minted_once_and_sent_with_the_port() {
    let proxy = Stub::start(|_| Resp::json(200, serde_json::from_str(HEALTHY).unwrap()));
    let cp = control_plane(proxy.url.clone(), false);
    let daemon = microvms(&cp).daemon("m-1").await.unwrap();
    daemon.health().await.unwrap();
    daemon.ping().await.unwrap_or_default();
    let seen = proxy.requests();
    assert!(seen.len() >= 2);
    for r in &seen {
        assert_eq!(r.header("x-aws-proxy-auth"), Some("tok-1"));
        assert_eq!(r.header("x-aws-proxy-port"), Some("9100"));
    }
    assert_eq!(
        cp.count("POST", &format!("{API}/microvms/m-1/auth-token")),
        1
    );
    let mint = cp
        .requests()
        .into_iter()
        .find(|r| r.path.ends_with("/auth-token"))
        .unwrap()
        .json();
    assert_eq!(mint["allowedPorts"][0]["port"], 9100);
    assert_eq!(mint["expirationInMinutes"], 30);
}

#[tokio::test]
async fn a_403_from_the_proxy_is_retried_once_with_a_fresh_token() {
    let proxy = Stub::start(|req| {
        if req.header("x-aws-proxy-auth") == Some("tok-2") {
            Resp::json(200, serde_json::from_str(HEALTHY).unwrap())
        } else {
            Resp::json(403, json!({"message": "token expired"}))
        }
    });
    let cp = control_plane(proxy.url.clone(), false);
    let daemon = microvms(&cp).daemon("m-1").await.unwrap();
    daemon.health().await.unwrap();
    assert_eq!(
        cp.count("POST", &format!("{API}/microvms/m-1/auth-token")),
        2
    );
    // The fresh token is the cached one from then on.
    daemon.health().await.unwrap();
    assert_eq!(
        cp.count("POST", &format!("{API}/microvms/m-1/auth-token")),
        2
    );
}

#[tokio::test]
async fn an_answer_without_a_proxy_token_is_an_error() {
    let cp = control_plane("http://127.0.0.1:1".into(), true);
    let daemon = microvms(&cp).daemon("m-1").await.unwrap();
    let e = daemon.health().await.unwrap_err();
    assert!(matches!(e, Error::Invalid(_)), "{e}");
    assert_eq!(
        e.to_string(),
        "CreateMicrovmAuthToken returned no X-aws-proxy-auth"
    );
}

#[tokio::test]
async fn a_refused_token_request_is_an_aws_error() {
    let cp = Stub::start(|req| {
        if req.path.ends_with("/auth-token") {
            Resp::error(403, "AccessDeniedException", "no CreateMicrovmAuthToken")
        } else {
            Resp::ok(vm("m-1", "RUNNING", "http://127.0.0.1:1"))
        }
    });
    let daemon = microvms(&cp).daemon("m-1").await.unwrap();
    let e = daemon.health().await.unwrap_err();
    assert_eq!(
        e.to_string(),
        "AccessDeniedException: no CreateMicrovmAuthToken"
    );
}

#[tokio::test]
async fn a_tunnel_offers_the_token_as_websocket_subprotocols() {
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (offered, seen) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let mut offered = Some(offered);
        let callback = move |req: &Request, mut resp: Response| {
            let h = |n: &str| {
                req.headers()
                    .get(n)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string()
            };
            let _ = offered.take().unwrap().send((
                req.uri().to_string(),
                h("sec-websocket-protocol"),
                h("x-aws-proxy-auth"),
            ));
            resp.headers_mut()
                .insert("sec-websocket-protocol", "lambda-microvms".parse().unwrap());
            Ok(resp)
        };
        let ws = tokio_tungstenite::accept_hdr_async(sock, callback)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        drop(ws);
    });
    let cp = control_plane(format!("http://127.0.0.1:{port}"), false);
    let daemon = microvms(&cp).daemon("m-1").await.unwrap();
    let _tunnel = daemon.tcp_open(5432).await.unwrap();
    let (uri, protocols, auth) = seen.await.unwrap();
    assert_eq!(uri, "/v1/tcp?port=5432");
    assert_eq!(auth, "tok-1");
    assert_eq!(
        protocols,
        "lambda-microvms.authentication.tok-1, lambda-microvms, lambda-microvms.port.9100"
    );
}
