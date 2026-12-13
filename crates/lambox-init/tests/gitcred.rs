//! git's credential helper, run as git runs it, against a stub broker on loopback.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;

/// A broker that answers one request with `reply` and reports the request it got.
fn stub(reply: &'static str) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut raw = Vec::new();
        let mut buf = [0u8; 2048];
        while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = conn.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
        }
        let _ = tx.send(String::from_utf8_lossy(&raw).into_owned());
        let _ = conn.write_all(reply.as_bytes());
    });
    (url, rx)
}

fn token_file(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("lambox-gitcred-{name}-{}", std::process::id()));
    std::fs::write(&path, "session-token\n").unwrap();
    path
}

fn helper(args: &[&str], stdin: &str, env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lambox-init"));
    command
        .arg("git-credential")
        .args(args)
        .env_remove("LAMBOX_CREDS_URL")
        .env_remove("LAMBOX_CREDS_TOKEN_FILE")
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn get(stdin: &str, env: &[(&str, &str)]) -> (i32, String, String) {
    let out = helper(&["get"], stdin, env);
    (
        out.status.code().unwrap(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

const REQUEST: &str = "protocol=https\nhost=github.com\npath=org/app.git\n\n";

const OK: &str = "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n{\"username\":\"x-access-token\",\"password\":\"ghs_1\",\"expires_at\":\"2026-12-10T18:00:00Z\"}";

#[test]
fn a_session_gets_the_brokers_credential() {
    let (url, seen) = stub(OK);
    let file = token_file("ok");
    let (code, out, err) = get(
        REQUEST,
        &[
            ("LAMBOX_CREDS_URL", &url),
            ("LAMBOX_CREDS_TOKEN_FILE", file.to_str().unwrap()),
        ],
    );
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(
        out,
        "username=x-access-token\npassword=ghs_1\npassword_expiry_utc=1796925600\n"
    );
    let request = seen.recv().unwrap();
    assert!(
        request.starts_with("GET /v1/creds/git?host=github.com&path=org%2Fapp.git HTTP/1.1"),
        "{request}"
    );
    assert!(
        request.contains("Authorization: session-token\r\n"),
        "{request}"
    );
    let _ = std::fs::remove_file(file);
}

#[test]
fn a_request_without_a_path_asks_for_the_host() {
    let (url, seen) = stub(OK);
    let file = token_file("nopath");
    let (code, _, _) = get(
        "protocol=https\nhost=github.com\n\n",
        &[
            ("LAMBOX_CREDS_URL", &url),
            ("LAMBOX_CREDS_TOKEN_FILE", file.to_str().unwrap()),
        ],
    );
    assert_eq!(code, 0);
    assert!(
        seen.recv()
            .unwrap()
            .starts_with("GET /v1/creds/git?host=github.com HTTP/1.1")
    );
    let _ = std::fs::remove_file(file);
}

#[test]
fn requests_the_broker_does_not_serve_print_nothing() {
    for request in [
        "protocol=ssh\nhost=github.com\n\n",
        "protocol=https\n\n",
        "\n",
    ] {
        // No broker is configured: asking one would fail, so success shows none was asked.
        assert_eq!(
            get(request, &[]),
            (0, String::new(), String::new()),
            "{request:?}"
        );
    }
}

#[test]
fn store_and_erase_do_nothing_and_other_verbs_are_a_usage_error() {
    for verb in ["store", "erase"] {
        assert_eq!(helper(&[verb], REQUEST, &[]).status.code(), Some(0));
    }
    let out = helper(&["bogus"], "", &[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("usage"));
    assert_eq!(helper(&[], "", &[]).status.code(), Some(2));
}

#[test]
fn a_session_without_git_says_so() {
    let (code, _, err) = get(REQUEST, &[]);
    assert_eq!(code, 1);
    assert!(err.contains("LAMBOX_CREDS_URL is not set"), "{err}");

    let (code, _, err) = get(REQUEST, &[("LAMBOX_CREDS_URL", "http://10.0.0.1:9180")]);
    assert_eq!(code, 1);
    assert!(err.contains("is not http://127.0.0.1"), "{err}");

    let (code, _, err) = get(REQUEST, &[("LAMBOX_CREDS_URL", "http://127.0.0.1:9")]);
    assert_eq!(code, 1);
    assert!(err.contains("LAMBOX_CREDS_TOKEN_FILE is not set"), "{err}");

    let (code, _, err) = get(
        REQUEST,
        &[
            ("LAMBOX_CREDS_URL", "http://127.0.0.1:9"),
            ("LAMBOX_CREDS_TOKEN_FILE", "/nonexistent/token"),
        ],
    );
    assert_eq!(code, 1);
    assert!(err.contains("cannot read /nonexistent/token"), "{err}");
}

#[test]
fn an_unreachable_broker_is_an_error() {
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let file = token_file("down");
    let (code, _, err) = get(
        REQUEST,
        &[
            ("LAMBOX_CREDS_URL", &format!("http://127.0.0.1:{port}/")),
            ("LAMBOX_CREDS_TOKEN_FILE", file.to_str().unwrap()),
        ],
    );
    assert_eq!(code, 1);
    assert!(err.contains("cannot reach the broker"), "{err}");
    let _ = std::fs::remove_file(file);
}

fn refused_with(reply: &'static str, name: &str) -> String {
    let (url, _seen) = stub(reply);
    let file = token_file(name);
    let (code, out, err) = get(
        REQUEST,
        &[
            ("LAMBOX_CREDS_URL", &url),
            ("LAMBOX_CREDS_TOKEN_FILE", file.to_str().unwrap()),
        ],
    );
    let _ = std::fs::remove_file(file);
    assert_eq!((code, out.as_str()), (1, ""), "{err}");
    err
}

#[test]
fn a_refusal_shows_the_brokers_message() {
    let err = refused_with(
        "HTTP/1.1 403 Forbidden\r\nconnection: close\r\n\r\n{\"message\":\"not your repository\"}",
        "refused",
    );
    assert!(
        err.contains("the broker refused (403): not your repository"),
        "{err}"
    );
    let err = refused_with(
        "HTTP/1.1 502 Bad Gateway\r\nconnection: close\r\n\r\nplain text",
        "plain",
    );
    assert!(
        err.contains("the broker refused (502): plain text"),
        "{err}"
    );
}

#[test]
fn a_malformed_answer_is_an_error() {
    let err = refused_with("HTTP/1.1 200 OK\r\n", "nohead");
    assert!(err.contains("no header end"), "{err}");
    let err = refused_with(
        "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n",
        "chunked",
    );
    assert!(err.contains("chunked"), "{err}");
    let err = refused_with("HTTP/1.1 200 OK\r\n\r\n{}", "nocred");
    assert!(err.contains("not a credential"), "{err}");
    let err = refused_with("garbage\r\n\r\n", "nostatus");
    assert!(err.contains("no status"), "{err}");
    let err = refused_with(
        "HTTP/1.1 200 OK\r\n\r\n{\"username\":\"u\",\"password\":\"p\\nx\",\"expires_at\":\"2026-12-10T18:00:00Z\"}",
        "newline",
    );
    assert!(err.contains("newline"), "{err}");
}
