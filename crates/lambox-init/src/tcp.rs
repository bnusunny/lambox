//! TCP tunnel (protocol draft, section 8): `GET /v1/tcp?port=N` upgrades to a WebSocket that
//! carries one TCP connection to `127.0.0.1:N` inside the guest.
//!
//! The daemon connects before it upgrades, so a port with nothing listening is an ordinary
//! HTTP error (502 `E_TCP_CONNECT`) the client can retry, not a WebSocket that opens and
//! dies. Binary frames carry raw bytes both ways. A text frame `{"op":"eof"}` is a half-close
//! from its sender. Close 1000 means both directions ended cleanly; close 1011 means the
//! guest connection failed, so the client should reset its local connection.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use lambox_proto::ErrorCode;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::exec::Failure;
use crate::state::Shared;

/// How long the connection to the guest port may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_CHUNK: usize = 64 * 1024;
pub const EOF_FRAME: &str = r#"{"op":"eof"}"#;

#[derive(Deserialize)]
pub struct TcpQuery {
    port: Option<String>,
}

/// One slot in the tunnel count, released when the tunnel ends.
struct Slot(Arc<Shared>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.tunnels.fetch_sub(1, Ordering::AcqRel);
    }
}

fn fail(
    status: StatusCode,
    code: ErrorCode,
    message: impl Into<String>,
    retryable: bool,
) -> Response {
    Failure(status, code, message.into(), retryable).into_response()
}

pub async fn open(
    State(shared): State<Arc<Shared>>,
    Query(q): Query<TcpQuery>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let port = match q.port.as_deref().map(str::parse::<u16>) {
        Some(Ok(p)) if p != 0 => p,
        _ => {
            return fail(
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
                "port must be 1 to 65535",
                false,
            );
        }
    };
    if port == shared.config.port || port == shared.config.creds_port {
        // The daemon's own port, hooks included, is reached directly, never through itself.
        // The credentials port answers a session's own processes only.
        return fail(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            "cannot tunnel to the daemon's own ports",
            false,
        );
    }
    if !shared.config.tcp_port_allowed(port) {
        return fail(
            StatusCode::FORBIDDEN,
            ErrorCode::TcpPortDenied,
            format!(
                "port {port} is not in this image's LAMBOX_INIT_TCP_ALLOWED_PORTS; tunnels may reach only those ports"
            ),
            false,
        );
    }
    if shared.lifecycle.lock().expect("lifecycle lock").suspended {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::NotReady,
            "the VM is suspending",
            true,
        );
    }
    let max = shared.config.tcp_max_tunnels;
    if shared.tunnels.fetch_add(1, Ordering::AcqRel) >= max {
        shared.tunnels.fetch_sub(1, Ordering::AcqRel);
        return fail(
            StatusCode::TOO_MANY_REQUESTS,
            ErrorCode::TcpLimit,
            format!("{max} tunnels are already open"),
            true,
        );
    }
    let slot = Slot(shared.clone());
    let stream = match tokio::time::timeout(
        CONNECT_TIMEOUT,
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            return fail(
                StatusCode::BAD_GATEWAY,
                ErrorCode::TcpConnect,
                format!("cannot connect to 127.0.0.1:{port}: {e}"),
                true,
            );
        }
        Err(_) => {
            return fail(
                StatusCode::BAD_GATEWAY,
                ErrorCode::TcpConnect,
                format!("connecting to 127.0.0.1:{port} timed out"),
                true,
            );
        }
    };
    let _ = stream.set_nodelay(true);
    upgrade.on_upgrade(move |socket| relay(socket, stream, slot))
}

fn close(code: u16, reason: &str) -> Message {
    // Close reasons are limited to 123 bytes.
    let mut reason = reason.to_string();
    while reason.len() > 123 {
        reason.pop();
    }
    Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    }))
}

async fn relay(socket: WebSocket, stream: TcpStream, _slot: Slot) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (mut tcp_rx, mut tcp_tx) = stream.into_split();
    let mut buf = vec![0u8; READ_CHUNK];
    // `guest_done`: the guest side sent EOF. `client_done`: the client sent its eof frame.
    let (mut guest_done, mut client_done) = (false, false);
    loop {
        if guest_done && client_done {
            let _ = ws_tx.send(close(1000, "")).await;
            return;
        }
        tokio::select! {
            read = tcp_rx.read(&mut buf), if !guest_done => match read {
                Ok(0) => {
                    guest_done = true;
                    if ws_tx.send(Message::Text(EOF_FRAME.into())).await.is_err() {
                        return;
                    }
                }
                Ok(n) => {
                    if ws_tx.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() {
                        return;
                    }
                }
                Err(e) => {
                    let _ = ws_tx.send(close(1011, &format!("guest connection failed: {e}"))).await;
                    return;
                }
            },
            message = ws_rx.next() => match message {
                Some(Ok(Message::Binary(data))) => {
                    if client_done {
                        continue; // bytes after the client's own eof are a protocol error; drop them
                    }
                    if let Err(e) = tcp_tx.write_all(&data).await {
                        let _ = ws_tx.send(close(1011, &format!("guest connection failed: {e}"))).await;
                        return;
                    }
                }
                Some(Ok(Message::Text(text))) => {
                    let is_eof = serde_json::from_str::<serde_json::Value>(text.as_str())
                        .is_ok_and(|v| v["op"] == "eof");
                    if is_eof && !client_done {
                        client_done = true;
                        let _ = tcp_tx.shutdown().await;
                    }
                }
                // The client closed or vanished: dropping the stream closes the guest side.
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_reasons_are_cut_to_the_protocol_limit() {
        let Message::Close(Some(frame)) = close(1011, &"x".repeat(500)) else {
            panic!("not a close frame");
        };
        assert_eq!((frame.code, frame.reason.len()), (1011, 123));
        let Message::Close(Some(frame)) = close(1000, "") else {
            panic!("not a close frame");
        };
        assert!(frame.reason.is_empty());
    }
}
