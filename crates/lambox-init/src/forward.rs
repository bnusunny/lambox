//! A minimal HTTP/1.1 client for the one job the daemon has as a client: forwarding a
//! lifecycle hook to the app on loopback. No redirects, no connection reuse, bounded sizes.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Largest response the daemon will read from an app hook.
const MAX_RESPONSE: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forwarded {
    pub status: u16,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardError {
    /// Nothing listens on the port.
    Refused,
    Timeout,
    /// The app answered with something that is not HTTP, or too much.
    Bad(String),
    Io(String),
}

impl std::fmt::Display for ForwardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused => write!(f, "the app's hook port refused the connection"),
            Self::Timeout => write!(f, "the app's hook did not answer in time"),
            Self::Bad(why) => write!(f, "the app's hook answered badly: {why}"),
            Self::Io(why) => write!(f, "talking to the app's hook failed: {why}"),
        }
    }
}

/// Send one request to `127.0.0.1:port` and read the whole response, all within `timeout`.
pub async fn forward(
    port: u16,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<Forwarded, ForwardError> {
    tokio::time::timeout(timeout, forward_inner(port, method, path, body))
        .await
        .unwrap_or(Err(ForwardError::Timeout))
}

async fn forward_inner(
    port: u16,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<Forwarded, ForwardError> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::ConnectionRefused => ForwardError::Refused,
            _ => ForwardError::Io(e.to_string()),
        })?;
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|e| ForwardError::Io(e.to_string()))?;
    stream
        .write_all(body)
        .await
        .map_err(|e| ForwardError::Io(e.to_string()))?;

    let mut raw = Vec::new();
    let mut limited = (&mut stream).take(MAX_RESPONSE as u64 + 1);
    limited
        .read_to_end(&mut raw)
        .await
        .map_err(|e| ForwardError::Io(e.to_string()))?;
    if raw.len() > MAX_RESPONSE {
        return Err(ForwardError::Bad(format!("more than {MAX_RESPONSE} bytes")));
    }
    parse_response(&raw)
}

/// Parse a complete HTTP/1.1 response that was read until the connection closed.
pub fn parse_response(raw: &[u8]) -> Result<Forwarded, ForwardError> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| ForwardError::Bad("no end of headers".into()))?;
    let head = std::str::from_utf8(&raw[..split])
        .map_err(|_| ForwardError::Bad("headers are not text".into()))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .filter(|_| status_line.starts_with("HTTP/1."))
        .ok_or_else(|| ForwardError::Bad(format!("bad status line {status_line:?}")))?;
    let chunked = lines.any(|l| {
        let l = l.to_ascii_lowercase();
        l.starts_with("transfer-encoding:") && l.contains("chunked")
    });
    let payload = &raw[split + 4..];
    let body = if chunked {
        decode_chunked(payload)?
    } else {
        payload.to_vec()
    };
    Ok(Forwarded { status, body })
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>, ForwardError> {
    let mut out = Vec::new();
    loop {
        let line_end = data
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| ForwardError::Bad("truncated chunk size".into()))?;
        let size_text = std::str::from_utf8(&data[..line_end])
            .map_err(|_| ForwardError::Bad("bad chunk size".into()))?;
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| ForwardError::Bad(format!("bad chunk size {size_text:?}")))?;
        data = &data[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if data.len() < size + 2 {
            return Err(ForwardError::Bad("truncated chunk".into()));
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn a_plain_response_is_parsed() {
        let r =
            parse_response(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\n\r\nwait")
                .unwrap();
        assert_eq!((r.status, r.body.as_slice()), (503, b"wait".as_slice()));
    }

    #[test]
    fn a_chunked_response_is_decoded() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(parse_response(raw).unwrap().body, b"hello world");
    }

    #[test]
    fn junk_is_refused_not_guessed() {
        assert!(parse_response(b"not http at all").is_err());
        assert!(parse_response(b"HTTP/1.1 abc OK\r\n\r\n").is_err());
        assert!(parse_response(b"SPDY/3 200 OK\r\n\r\n").is_err());
        assert!(
            parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n").is_err()
        );
    }

    async fn serve_once(reply: &'static [u8], delay: Duration) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            tokio::time::sleep(delay).await;
            let _ = s.write_all(reply).await;
        });
        port
    }

    #[tokio::test]
    async fn a_request_round_trips_to_a_local_server() {
        let port = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
            Duration::ZERO,
        )
        .await;
        let r = forward(port, "POST", "/x", b"{}", Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!((r.status, r.body.as_slice()), (200, b"ok".as_slice()));
    }

    #[tokio::test]
    async fn a_closed_port_is_reported_as_refused() {
        // Bound but never listening: connecting is refused, and no parallel test can take
        // the port the way it could one that was bound and dropped.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = socket.local_addr().unwrap().port();
        assert_eq!(
            forward(port, "POST", "/x", b"", Duration::from_secs(5)).await,
            Err(ForwardError::Refused)
        );
        drop(socket);
    }

    #[tokio::test]
    async fn a_slow_app_times_out() {
        let port = serve_once(b"HTTP/1.1 200 OK\r\n\r\n", Duration::from_secs(5)).await;
        assert_eq!(
            forward(port, "POST", "/x", b"", Duration::from_millis(100)).await,
            Err(ForwardError::Timeout)
        );
    }

    #[test]
    fn every_failure_has_a_sentence() {
        for (error, word) in [
            (ForwardError::Refused, "refused"),
            (ForwardError::Timeout, "in time"),
            (ForwardError::Bad("junk".into()), "answered badly: junk"),
            (ForwardError::Io("reset".into()), "failed: reset"),
        ] {
            assert!(error.to_string().contains(word), "{error}");
        }
    }

    #[test]
    fn a_chunk_cut_short_is_refused() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n9\r\nshort\r\n";
        assert_eq!(
            parse_response(raw),
            Err(ForwardError::Bad("truncated chunk".into()))
        );
    }

    #[tokio::test]
    async fn an_answer_larger_than_the_limit_is_refused() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
            let _ = s.write_all(&vec![b'x'; MAX_RESPONSE + 10]).await;
        });
        let got = forward(port, "POST", "/x", b"", Duration::from_secs(5)).await;
        assert!(matches!(got, Err(ForwardError::Bad(why)) if why.contains("more than")));
    }
}
