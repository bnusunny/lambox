//! TCP tunnels over a real socket (protocol draft, section 8): bytes both ways, half-close
//! in each direction, connect failures, resets, limits and refused ports.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use lmv_init::config::Config;
use lmv_init::state::{Shared, sha256_hex};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

const TOKEN: &str = "tcp-test-token";
type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

async fn daemon_with(config: Config) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    // As in production, the configured port is the one the daemon listens on.
    let config = Config { port, ..config };
    tokio::spawn(lmv_init::serve(Arc::new(Shared::new(config)), listener));
    let envelope = json!({"v": 1, "token_sha256": sha256_hex(TOKEN.as_bytes())}).to_string();
    let body = json!({"microvmId": "m", "runHookPayload": envelope}).to_string();
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let req = format!(
        "POST /aws/lambda-microvms/runtime/v1/run HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    port
}

async fn daemon() -> u16 {
    daemon_with(Config::default()).await
}

/// Open a tunnel. `Err` carries the HTTP status and body of a refused upgrade.
async fn tunnel(daemon: u16, query: &str, token: &str) -> Result<Ws, (u16, String)> {
    let mut request = format!("ws://127.0.0.1:{daemon}/v1/tcp{query}")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse().unwrap());
    match tokio_tungstenite::connect_async(request).await {
        Ok((ws, _)) => Ok(ws),
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            let status = response.status().as_u16();
            let body = response
                .body()
                .as_ref()
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            Err((status, body))
        }
        Err(e) => panic!("unexpected error: {e}"),
    }
}

/// A guest service: echoes everything, then half-closes when the client half-closes.
async fn echo_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let (mut r, mut w) = s.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
                let _ = w.shutdown().await;
            });
        }
    });
    port
}

#[derive(Debug, Default)]
struct Received {
    data: Vec<u8>,
    eof: bool,
    close: Option<(u16, String)>,
}

/// Read until the daemon closes.
async fn drain(ws: &mut Ws) -> Received {
    let mut got = Received::default();
    let reading = async {
        while let Some(message) = ws.next().await {
            match message.unwrap() {
                Message::Binary(b) => got.data.extend_from_slice(&b),
                Message::Text(t) => {
                    assert_eq!(t.as_str(), r#"{"op":"eof"}"#);
                    got.eof = true;
                }
                Message::Close(frame) => {
                    got.close = frame.map(|f| (u16::from(f.code), f.reason.to_string()));
                    break;
                }
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), reading)
        .await
        .expect("the tunnel ended");
    got
}

fn eof() -> Message {
    Message::Text(r#"{"op":"eof"}"#.into())
}

#[tokio::test]
async fn bytes_cross_both_ways_and_a_double_half_close_ends_with_1000() {
    let (d, echo) = (daemon().await, echo_server().await);
    let mut ws = tunnel(d, &format!("?port={echo}"), TOKEN).await.unwrap();
    // 4 MiB, in uneven pieces, so frames do not line up with writes.
    let payload: Vec<u8> = (0..4 * 1024 * 1024u32)
        .map(|i| (i * 7 % 251) as u8)
        .collect();
    let sender = {
        let chunks: Vec<Vec<u8>> = payload.chunks(100_003).map(<[u8]>::to_vec).collect();
        async move {
            for chunk in chunks {
                ws.send(Message::Binary(chunk.into())).await.unwrap();
            }
            ws.send(eof()).await.unwrap();
            ws
        }
    };
    let mut ws = sender.await;
    let got = drain(&mut ws).await;
    assert_eq!(got.data.len(), payload.len());
    assert!(got.data == payload, "the echoed bytes differ");
    assert!(got.eof, "the guest's half-close arrives as an eof frame");
    assert_eq!(got.close.map(|c| c.0), Some(1000));
}

#[tokio::test]
async fn a_guest_half_close_still_lets_the_client_send() {
    let d = daemon().await;
    // The service writes a greeting, half-closes, then reads until EOF and reports the count
    // on a channel.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(b"hello").await.unwrap();
        s.shutdown().await.unwrap();
        let mut rest = Vec::new();
        s.read_to_end(&mut rest).await.unwrap();
        let _ = tx.send(rest);
    });
    let mut ws = tunnel(d, &format!("?port={port}"), TOKEN).await.unwrap();
    let mut greeting = Vec::new();
    let reading = async {
        loop {
            match ws.next().await.unwrap().unwrap() {
                Message::Binary(b) => greeting.extend_from_slice(&b),
                Message::Text(_) => break,
                other => panic!("unexpected {other:?}"),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), reading)
        .await
        .expect("the guest's eof frame arrives");
    assert_eq!(greeting, b"hello");
    ws.send(Message::Binary(b"after the guest closed".to_vec().into()))
        .await
        .unwrap();
    ws.send(eof()).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .unwrap()
            .unwrap(),
        b"after the guest closed"
    );
    assert_eq!(drain(&mut ws).await.close.map(|c| c.0), Some(1000));
}

#[tokio::test]
async fn a_guest_reset_closes_with_1011() {
    let d = daemon().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let mut s = s;
        s.write_all(b"partial").await.unwrap();
        // Unread data in the receive buffer makes close send a RST.
        tokio::time::sleep(Duration::from_millis(200)).await;
        drop(s);
    });
    let mut ws = tunnel(d, &format!("?port={port}"), TOKEN).await.unwrap();
    ws.send(Message::Binary(b"unread by the guest".to_vec().into()))
        .await
        .unwrap();
    let got = drain(&mut ws).await;
    assert_eq!(got.data, b"partial");
    let (code, reason) = got.close.expect("a close frame");
    assert_eq!(code, u16::from(CloseCode::Error), "reason: {reason}");
    assert!(reason.contains("guest connection failed"), "{reason}");
}

#[tokio::test]
async fn a_port_with_nothing_listening_is_a_retryable_502() {
    let d = daemon().await;
    // Bind then drop, so the port is very likely closed.
    let port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (status, body) = tunnel(d, &format!("?port={port}"), TOKEN)
        .await
        .err()
        .unwrap();
    assert_eq!(status, 502);
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        (body["code"].as_str(), body["retryable"].as_bool()),
        (Some("E_TCP_CONNECT"), Some(true))
    );
}

#[tokio::test]
async fn bad_ports_and_bad_tokens_are_refused() {
    let d = daemon().await;
    for query in [
        "",
        "?port=0",
        "?port=70000",
        "?port=http",
        &format!("?port={d}"),
    ] {
        let (status, body) = tunnel(d, query, TOKEN).await.err().unwrap();
        assert_eq!(status, 400, "{query}: {body}");
        assert!(body.contains("E_BAD_REQUEST"), "{query}: {body}");
    }
    let echo = echo_server().await;
    let (status, _) = tunnel(d, &format!("?port={echo}"), "wrong")
        .await
        .err()
        .unwrap();
    assert_eq!(status, 401);
}

#[tokio::test]
async fn the_tunnel_limit_is_enforced_and_released() {
    let config = Config {
        tcp_max_tunnels: 1,
        ..Config::default()
    };
    let (d, echo) = (daemon_with(config).await, echo_server().await);
    let mut first = tunnel(d, &format!("?port={echo}"), TOKEN).await.unwrap();
    let (status, body) = tunnel(d, &format!("?port={echo}"), TOKEN)
        .await
        .err()
        .unwrap();
    assert_eq!(status, 429);
    assert!(body.contains("E_TCP_LIMIT"));
    first.send(eof()).await.unwrap();
    drain(&mut first).await;
    // The slot is released when the first tunnel ends.
    let mut opened = None;
    for _ in 0..50 {
        if let Ok(ws) = tunnel(d, &format!("?port={echo}"), TOKEN).await {
            opened = Some(ws);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        opened.is_some(),
        "a new tunnel opens after the first one ends"
    );
}

#[tokio::test]
async fn a_client_that_disappears_closes_the_guest_connection() {
    let d = daemon().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut all = Vec::new();
        let _ = s.read_to_end(&mut all).await; // returns when the daemon drops its side
        let _ = tx.send(all);
    });
    let mut ws = tunnel(d, &format!("?port={port}"), TOKEN).await.unwrap();
    ws.send(Message::Binary(b"bye".to_vec().into()))
        .await
        .unwrap();
    ws.close(None).await.unwrap();
    drop(ws);
    let seen = tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .expect("the guest side was closed")
        .unwrap();
    assert_eq!(seen, b"bye");
}
