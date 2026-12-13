//! TCP tunnels over a real socket (protocol draft, section 8): bytes both ways, half-close
//! in each direction, connect failures, resets, limits and refused ports.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use lambox_init::config::Config;
use lambox_init::state::Shared;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

async fn daemon_with(config: Config) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    // As in production, the configured port is the one the daemon listens on.
    let config = Config { port, ..config };
    tokio::spawn(lambox_init::serve(Arc::new(Shared::new(config)), listener));
    let body = json!({"microvmId": "m"}).to_string();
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
async fn tunnel(daemon: u16, query: &str) -> Result<Ws, (u16, String)> {
    let request = format!("ws://127.0.0.1:{daemon}/v1/tcp{query}")
        .into_client_request()
        .unwrap();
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
    let mut ws = tunnel(d, &format!("?port={echo}")).await.unwrap();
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
    let mut ws = tunnel(d, &format!("?port={port}")).await.unwrap();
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
    let mut ws = tunnel(d, &format!("?port={port}")).await.unwrap();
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
    let (status, body) = tunnel(d, &format!("?port={port}")).await.err().unwrap();
    assert_eq!(status, 502);
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        (body["code"].as_str(), body["retryable"].as_bool()),
        (Some("E_TCP_CONNECT"), Some(true))
    );
}

#[tokio::test]
async fn bad_ports_are_refused() {
    let d = daemon().await;
    for query in [
        "",
        "?port=0",
        "?port=70000",
        "?port=http",
        &format!("?port={d}"),
    ] {
        let (status, body) = tunnel(d, query).await.err().unwrap();
        assert_eq!(status, 400, "{query}: {body}");
        assert!(body.contains("E_BAD_REQUEST"), "{query}: {body}");
    }
}

/// A daemon that lets tunnels reach only `ranges`.
async fn allow_only(ranges: Vec<(u16, u16)>) -> u16 {
    daemon_with(Config {
        tcp_allowed_ports: Some(ranges),
        ..Config::default()
    })
    .await
}

#[tokio::test]
async fn a_port_in_the_allow_list_is_reached_and_any_other_is_refused_with_403() {
    let echo = echo_server().await;
    let other = echo_server().await;
    let d = allow_only(vec![(echo, echo)]).await;
    let mut ws = tunnel(d, &format!("?port={echo}")).await.unwrap();
    ws.send(Message::Binary(b"hi".to_vec().into()))
        .await
        .unwrap();
    ws.send(eof()).await.unwrap();
    assert_eq!(drain(&mut ws).await.data, b"hi");

    // The refused port has a live listener, so only the allow-list can be the reason.
    let (status, body) = tunnel(d, &format!("?port={other}")).await.err().unwrap();
    assert_eq!(status, 403, "{body}");
    let error: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(error["code"], "E_TCP_PORT_DENIED", "{body}");
    assert_eq!(error["retryable"], false, "{body}");
    assert!(body.contains("LAMBOX_INIT_TCP_ALLOWED_PORTS"), "{body}");
}

#[tokio::test]
async fn ranges_in_the_allow_list_include_both_ends() {
    let echo = echo_server().await;
    let d = allow_only(vec![(echo.saturating_sub(1), echo)]).await;
    assert!(tunnel(d, &format!("?port={echo}")).await.is_ok());
    // The range's lower end is allowed (the connect then fails: nothing listens there).
    let (status, body) = tunnel(d, &format!("?port={}", echo - 1))
        .await
        .err()
        .unwrap();
    assert_eq!(
        (status, body.contains("E_TCP_CONNECT")),
        (502, true),
        "{body}"
    );
    let (status, _) = tunnel(d, &format!("?port={}", echo - 2))
        .await
        .err()
        .unwrap();
    assert_eq!(status, 403);
    if echo < u16::MAX {
        let (status, _) = tunnel(d, &format!("?port={}", echo + 1))
            .await
            .err()
            .unwrap();
        assert_eq!(status, 403);
    }
}

#[tokio::test]
async fn the_daemons_own_ports_are_refused_even_when_listed() {
    let creds = Config::default().creds_port;
    let d = allow_only(vec![(1, 65535)]).await;
    for port in [d, creds] {
        let (status, body) = tunnel(d, &format!("?port={port}")).await.err().unwrap();
        assert_eq!(status, 400, "{port}: {body}");
        assert!(body.contains("E_BAD_REQUEST"), "{port}: {body}");
    }
}

#[tokio::test]
async fn without_an_allow_list_every_port_is_reachable() {
    let echo = echo_server().await;
    let d = daemon().await;
    assert!(tunnel(d, &format!("?port={echo}")).await.is_ok());
}

#[tokio::test]
async fn the_tunnel_limit_is_enforced_and_released() {
    let config = Config {
        tcp_max_tunnels: 1,
        ..Config::default()
    };
    let (d, echo) = (daemon_with(config).await, echo_server().await);
    let mut first = tunnel(d, &format!("?port={echo}")).await.unwrap();
    let (status, body) = tunnel(d, &format!("?port={echo}")).await.err().unwrap();
    assert_eq!(status, 429);
    assert!(body.contains("E_TCP_LIMIT"));
    first.send(eof()).await.unwrap();
    drain(&mut first).await;
    // The slot is released when the first tunnel ends.
    let mut opened = None;
    for _ in 0..50 {
        if let Ok(ws) = tunnel(d, &format!("?port={echo}")).await {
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
    let mut ws = tunnel(d, &format!("?port={port}")).await.unwrap();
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

async fn run_hook(port: u16, name: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let req = format!(
        "POST /aws/lambda-microvms/runtime/v1/{name} HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    out
}

#[tokio::test]
async fn a_suspending_vm_takes_no_new_tunnels() {
    let (d, echo) = (daemon().await, echo_server().await);
    assert!(run_hook(d, "suspend").await.starts_with("HTTP/1.1 200"));
    let (status, body) = tunnel(d, &format!("?port={echo}")).await.err().unwrap();
    assert_eq!(status, 503);
    assert!(body.contains("E_NOT_READY"), "{body}");
    assert!(run_hook(d, "resume").await.starts_with("HTTP/1.1 200"));
    assert!(tunnel(d, &format!("?port={echo}")).await.is_ok());
}

#[tokio::test]
async fn bytes_after_the_clients_own_eof_are_dropped_and_other_frames_ignored() {
    let (d, echo) = (daemon().await, echo_server().await);
    let mut ws = tunnel(d, &format!("?port={echo}")).await.unwrap();
    ws.send(Message::Binary(b"kept".to_vec().into()))
        .await
        .unwrap();
    ws.send(Message::Ping(b"hi".to_vec().into())).await.unwrap();
    ws.send(Message::Text("not json".into())).await.unwrap();
    ws.send(Message::Text(r#"{"op":"other"}"#.into()))
        .await
        .unwrap();
    ws.send(eof()).await.unwrap();
    ws.send(eof()).await.unwrap();
    ws.send(Message::Binary(b"dropped".to_vec().into()))
        .await
        .unwrap();
    let got = drain(&mut ws).await;
    assert_eq!(got.data, b"kept");
    assert!(got.eof);
    assert_eq!(got.close.map(|c| c.0), Some(u16::from(CloseCode::Normal)));
}

#[tokio::test]
async fn a_guest_that_hangs_up_fails_the_clients_next_write() {
    let d = daemon().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        drop(s);
    });
    let mut ws = tunnel(d, &format!("?port={port}")).await.unwrap();
    let mut closed = None;
    for _ in 0..50 {
        if ws
            .send(Message::Binary(vec![7u8; 4096].into()))
            .await
            .is_err()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        if let Ok(Some(Ok(Message::Close(frame)))) =
            tokio::time::timeout(Duration::from_millis(5), ws.next()).await
        {
            closed = frame.map(|f| (u16::from(f.code), f.reason.to_string()));
            break;
        }
    }
    let (code, reason) = closed.expect("the daemon closed the tunnel");
    assert_eq!(code, u16::from(CloseCode::Error), "{reason}");
}
