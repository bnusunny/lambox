//! Exec over a real socket: start, observe, stream, stdin, signals, timeout, kill, ack,
//! retention and admission (protocol draft, section 6).

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use lambox_init::config::Config;
use lambox_init::state::Shared;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

struct Daemon {
    port: u16,
}

async fn daemon_with(config: Config) -> Daemon {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    // As in production, the configured port is the one the daemon listens on (the peer
    // check looks connections up by it).
    let shared = Arc::new(Shared::new(Config { port, ..config }));
    let _ = lambox_init::reaper::Reaper::global();
    tokio::spawn(lambox_init::serve(shared, listener));
    let d = Daemon { port };
    let body = json!({"microvmId": "m"}).to_string();
    assert_eq!(
        d.raw("POST", "/aws/lambda-microvms/runtime/v1/run", &body)
            .await
            .0,
        200
    );
    d
}

async fn daemon() -> Daemon {
    daemon_with(Config::default()).await
}

impl Daemon {
    async fn raw(&self, method: &str, path: &str, body: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).await.unwrap();
        let status = raw.split(' ').nth(1).unwrap().parse().unwrap();
        let body = raw
            .split_once("\r\n\r\n")
            .map(|(_, b)| b.to_string())
            .unwrap_or_default();
        (status, body)
    }

    async fn call(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let text = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let (status, body) = self.raw(method, path, &text).await;
        (status, serde_json::from_str(&body).unwrap_or(Value::Null))
    }

    async fn start(&self, request: Value) -> (u16, Value) {
        self.call("POST", "/v1/exec", request).await
    }

    async fn wait_done(&self, id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let (status, info) = self
                .call("GET", &format!("/v1/exec/{id}"), Value::Null)
                .await;
            assert_eq!(status, 200, "{info}");
            if info["state"] != "running" {
                return info;
            }
            assert!(Instant::now() < deadline, "exec {id} did not finish");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn connect(
        &self,
        id: &str,
        query: &str,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>> {
        let request = format!("ws://127.0.0.1:{}/v1/exec/{id}/stream{query}", self.port)
            .into_client_request()
            .unwrap();
        tokio_tungstenite::connect_async(request)
            .await
            .expect("the stream upgrades")
            .0
    }
}

/// What a stream delivered until the daemon closed it.
#[derive(Default, Debug)]
struct Transcript {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    events: Vec<Value>,
    close_code: Option<u16>,
}

impl Transcript {
    fn exit(&self) -> &Value {
        self.events
            .iter()
            .find(|e| e["event"] == "exit")
            .expect("an exit event")
    }
}

async fn read_all(
    mut ws: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
) -> Transcript {
    let mut t = Transcript::default();
    let reading = async {
        while let Some(message) = ws.next().await {
            match message.unwrap() {
                Message::Binary(b) => match b[0] {
                    1 => t.stdout.extend_from_slice(&b[1..]),
                    2 => t.stderr.extend_from_slice(&b[1..]),
                    3 => t.events.push(serde_json::from_slice(&b[1..]).unwrap()),
                    other => panic!("unexpected channel {other}"),
                },
                Message::Close(frame) => {
                    t.close_code = frame.map(|f| u16::from(f.code));
                    break;
                }
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), reading)
        .await
        .expect("the stream ended");
    t
}

fn sh(id: &str, script: &str) -> Value {
    json!({"id": id, "argv": ["/bin/sh", "-c", script]})
}

#[tokio::test]
async fn output_streams_by_channel_and_ends_with_the_exit_event() {
    let d = daemon().await;
    let (status, info) = d.start(sh("a", "printf out; printf err >&2; exit 3")).await;
    assert_eq!(status, 201, "{info}");
    assert_eq!(info["state"], "running");
    assert!(info["started_at"].as_str().unwrap().ends_with('Z'));

    let t = read_all(d.connect("a", "").await).await;
    assert_eq!(t.stdout, b"out");
    assert_eq!(t.stderr, b"err");
    assert_eq!(t.close_code, Some(1000));
    let result = &t.exit()["result"];
    assert_eq!(
        (result["kind"].as_str(), result["code"].as_i64()),
        (Some("exited"), Some(3))
    );
    assert_eq!(
        (
            result["stdout_bytes"].as_u64(),
            result["stderr_bytes"].as_u64()
        ),
        (Some(3), Some(3))
    );

    let info = d.wait_done("a").await;
    assert_eq!(info["state"], "exited");
    assert_eq!(info["result"]["code"], 3);
}

#[tokio::test]
async fn output_spanning_many_frames_all_arrives_before_the_exit_event() {
    let d = daemon().await;
    // 1 MiB on stdout and 300 KiB on stderr: many 64 KiB frames per channel.
    d.start(sh(
        "big",
        "head -c 1048576 /dev/zero; head -c 307200 /dev/zero >&2",
    ))
    .await;
    d.wait_done("big").await;
    let mut ws = d.connect("big", "").await;
    let (mut out, mut err, mut exit_seen_after) = (0usize, 0usize, None);
    while let Some(message) = ws.next().await {
        match message.unwrap() {
            Message::Binary(b) => match b[0] {
                1 => out += b.len() - 1,
                2 => err += b.len() - 1,
                3 => {
                    let event: Value = serde_json::from_slice(&b[1..]).unwrap();
                    if event["event"] == "exit" {
                        exit_seen_after = Some((out, err));
                    }
                }
                _ => {}
            },
            Message::Close(_) => break,
            _ => {}
        }
    }
    assert_eq!(exit_seen_after, Some((1_048_576, 307_200)));
}

#[tokio::test]
async fn a_reconnect_resumes_from_the_given_offsets() {
    let d = daemon().await;
    d.start(sh("r", "printf abcdef; printf XYZ >&2")).await;
    d.wait_done("r").await;
    let t = read_all(d.connect("r", "?stdout=3&stderr=1").await).await;
    assert_eq!(t.stdout, b"def");
    assert_eq!(t.stderr, b"YZ");
    assert_eq!(t.exit()["result"]["truncated"], false);
}

#[tokio::test]
async fn output_past_the_ring_is_reported_as_a_gap_and_truncated() {
    let config = Config {
        exec_ring_bytes: 4,
        ..Config::default()
    };
    let d = daemon_with(config).await;
    d.start(sh("g", "printf 0123456789")).await;
    d.wait_done("g").await;
    let t = read_all(d.connect("g", "").await).await;
    assert_eq!(t.stdout, b"6789");
    let gap = t
        .events
        .iter()
        .find(|e| e["event"] == "gap")
        .expect("a gap event");
    assert_eq!(
        (
            gap["channel"].as_u64(),
            gap["from"].as_u64(),
            gap["to"].as_u64()
        ),
        (Some(1), Some(0), Some(6))
    );
    assert_eq!(t.exit()["result"]["truncated"], true);
    assert_eq!(t.exit()["result"]["stdout_bytes"], 10);
}

#[tokio::test]
async fn stdin_frames_reach_the_process_and_stdin_close_ends_it() {
    let d = daemon().await;
    let (status, _) = d
        .start(json!({"id": "cat", "argv": ["cat"], "stdin": true}))
        .await;
    assert_eq!(status, 201);
    let mut ws = d.connect("cat", "").await;
    let mut frame = vec![4u8];
    frame.extend_from_slice(b"hello stdin");
    ws.send(Message::Binary(frame.into())).await.unwrap();
    let mut close = vec![5u8];
    close.extend_from_slice(br#"{"op":"stdin_close"}"#);
    ws.send(Message::Binary(close.into())).await.unwrap();
    let t = read_all(ws).await;
    assert_eq!(t.stdout, b"hello stdin");
    assert_eq!(t.exit()["result"]["code"], 0);
}

#[tokio::test]
async fn the_environment_starts_empty_unless_the_image_env_is_asked_for() {
    let d = daemon().await;
    d.start(json!({"id": "e", "argv": ["env"], "env": {"ONLY": "this"}}))
        .await;
    let t = read_all(d.connect("e", "").await).await;
    let mut lines: Vec<String> = String::from_utf8(t.stdout)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    lines.sort();
    assert_eq!(
        lines,
        [
            "ONLY=this".to_string(),
            format!("PATH={}", lambox_init::exec::DEFAULT_PATH)
        ]
    );

    d.start(json!({"id": "e2", "argv": ["env"], "inherit_image_env": true}))
        .await;
    let t = read_all(d.connect("e2", "").await).await;
    let text = String::from_utf8(t.stdout).unwrap();
    // The test process's own PATH is part of the image environment here.
    assert!(text.lines().any(|l| l.starts_with("PATH=")), "{text}");
    assert!(!text.contains("LAMBOX_INIT_"));
}

#[tokio::test]
async fn a_repeated_identical_start_returns_the_same_exec_and_a_different_one_conflicts() {
    let d = daemon().await;
    let request = sh("same", "sleep 5");
    assert_eq!(d.start(request.clone()).await.0, 201);
    assert_eq!(d.start(request).await.0, 200);
    let (status, body) = d.start(sh("same", "sleep 6")).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("E_EXEC_CONFLICT"))
    );
    d.call("POST", "/v1/exec/same/kill", Value::Null).await;
}

#[tokio::test]
async fn the_timeout_is_enforced_by_the_daemon() {
    let d = daemon().await;
    let started = Instant::now();
    let request =
        json!({"id": "t", "argv": ["sleep", "30"], "timeout_sec": 1, "kill_grace_sec": 1});
    assert_eq!(d.start(request).await.0, 201);
    let info = d.wait_done("t").await;
    assert_eq!(info["result"]["kind"], "timeout");
    assert_eq!(info["result"]["signal"], "TERM");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn kill_escalates_to_kill_when_term_is_ignored() {
    let d = daemon().await;
    let request = json!({"id": "k", "argv": ["/bin/sh", "-c", "trap '' TERM; while :; do sleep 0.1; done"], "kill_grace_sec": 1});
    assert_eq!(d.start(request).await.0, 201);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(d.call("POST", "/v1/exec/k/kill", Value::Null).await.0, 202);
    let info = d.wait_done("k").await;
    assert_eq!(info["result"]["kind"], "killed");
    assert_eq!(info["result"]["signal"], "KILL");
}

#[tokio::test]
async fn a_signal_reaches_the_process_group() {
    let d = daemon().await;
    d.start(sh("s", "sleep 30")).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (status, _) = d
        .call("POST", "/v1/exec/s/signal", json!({"sig": "TERM"}))
        .await;
    assert_eq!(status, 200);
    let info = d.wait_done("s").await;
    assert_eq!(
        (
            info["result"]["kind"].as_str(),
            info["result"]["signal"].as_str()
        ),
        (Some("signaled"), Some("TERM"))
    );
    let (status, body) = d
        .call("POST", "/v1/exec/s/signal", json!({"sig": "TERM"}))
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("E_EXEC_CONFLICT"))
    );
    let (status, body) = d
        .call("POST", "/v1/exec/s/signal", json!({"sig": "SEGV"}))
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (400, Some("E_BAD_REQUEST"))
    );
}

#[tokio::test]
async fn ack_releases_a_finished_exec_only() {
    let d = daemon().await;
    d.start(sh("run", "sleep 5")).await;
    let (status, body) = d.call("POST", "/v1/exec/run/ack", Value::Null).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("E_EXEC_CONFLICT"))
    );
    d.call("POST", "/v1/exec/run/kill", Value::Null).await;

    d.start(sh("done", "true")).await;
    d.wait_done("done").await;
    assert_eq!(
        d.call("POST", "/v1/exec/done/ack", Value::Null).await.0,
        204
    );
    let (status, body) = d.call("GET", "/v1/exec/done", Value::Null).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("E_EXEC_NOT_FOUND"))
    );
}

#[tokio::test]
async fn admission_follows_the_envelope_limit() {
    let d = daemon_with(Config {
        exec_max: 1,
        ..Config::default()
    })
    .await;
    assert_eq!(d.start(sh("one", "sleep 5")).await.0, 201);
    let (status, body) = d.start(sh("two", "sleep 5")).await;
    assert_eq!(
        (status, body["code"].as_str(), body["retryable"].as_bool()),
        (429, Some("E_EXEC_LIMIT"), Some(true))
    );
    d.call("POST", "/v1/exec/one/kill", Value::Null).await;
    d.wait_done("one").await;
    assert_eq!(d.start(sh("two", "true")).await.0, 201);
}

#[tokio::test]
async fn start_failures_are_reported_and_leave_nothing_behind() {
    let d = daemon().await;
    for (request, code) in [
        (
            json!({"id": "x", "argv": ["/no/such/program"]}),
            "E_EXEC_START",
        ),
        (
            json!({"id": "x", "argv": ["no-such-program-anywhere"]}),
            "E_EXEC_START",
        ),
        (
            json!({"id": "x", "argv": ["true"], "cwd": "/no/such/dir"}),
            "E_EXEC_START",
        ),
        (
            json!({"id": "x", "argv": ["true"], "user": "no-such-user-here"}),
            "E_EXEC_START",
        ),
        (json!({"id": "x", "argv": []}), "E_BAD_REQUEST"),
        (json!({"id": "a/b", "argv": ["true"]}), "E_BAD_REQUEST"),
        (json!({"argv": ["true"]}), "E_BAD_REQUEST"),
    ] {
        let (status, body) = d.start(request.clone()).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (400, Some(code)),
            "{request}"
        );
    }
    // The failed id was not recorded, so it can be used.
    assert_eq!(d.start(sh("x", "true")).await.0, 201);
}

#[tokio::test]
async fn the_exec_list_shows_argv_and_unknown_ids_are_404() {
    let d = daemon().await;
    d.start(sh("l", "true")).await;
    let (status, list) = d.call("GET", "/v1/exec", Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(list["execs"][0]["argv"], json!(["/bin/sh", "-c", "true"]));
    let (status, body) = d.call("GET", "/v1/exec/nope", Value::Null).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("E_EXEC_NOT_FOUND"))
    );
}

#[tokio::test]
async fn health_advertises_exec() {
    let d = daemon().await;
    let (_, body) = d.raw("GET", "/v1/health", "").await;
    assert!(body.contains(r#""features":["exec","#), "{body}");
}

// ------------------------------------------------------------ one-request exec (start=1)

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

fn control(value: Value) -> Message {
    let mut bytes = vec![5u8];
    bytes.extend_from_slice(value.to_string().as_bytes());
    Message::Binary(bytes.into())
}

/// Open a `start=1` socket and send its start frame.
async fn start_socket(d: &Daemon, path_id: &str, request: Value) -> Socket {
    let mut ws = d.connect(path_id, "?start=1&stdout=0&stderr=0").await;
    ws.send(control(json!({"op": "start", "request": request})))
        .await
        .unwrap();
    ws
}

/// Read frames until the exit event (or the close), without closing the socket.
async fn read_to_exit(ws: &mut Socket) -> Transcript {
    let mut t = Transcript::default();
    let reading = async {
        while let Some(message) = ws.next().await {
            match message.unwrap() {
                Message::Binary(b) => match b[0] {
                    1 => t.stdout.extend_from_slice(&b[1..]),
                    2 => t.stderr.extend_from_slice(&b[1..]),
                    3 => {
                        let event: Value = serde_json::from_slice(&b[1..]).unwrap();
                        let last = event["event"] == "exit";
                        t.events.push(event);
                        if last {
                            break;
                        }
                    }
                    other => panic!("unexpected channel {other}"),
                },
                Message::Close(frame) => {
                    t.close_code = frame.map(|f| u16::from(f.code));
                    break;
                }
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), reading)
        .await
        .expect("the stream reached the exit");
    t
}

async fn exec_status(d: &Daemon, id: &str) -> (u16, Value) {
    d.call("GET", &format!("/v1/exec/{id}"), Value::Null).await
}

#[tokio::test]
async fn a_start_socket_starts_streams_and_releases_on_ack() {
    let d = daemon().await;
    let mut ws = start_socket(&d, "one", sh("one", "printf out; printf err >&2; exit 4")).await;
    let t = read_to_exit(&mut ws).await;
    assert_eq!(t.stdout, b"out");
    assert_eq!(t.stderr, b"err");
    assert_eq!(t.exit()["result"]["code"], 4, "{:?}", t.events);
    ws.send(control(json!({"op": "ack"}))).await.unwrap();
    let rest = read_all(ws).await;
    assert_eq!(rest.close_code, Some(1000));
    let (status, body) = exec_status(&d, "one").await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("E_EXEC_NOT_FOUND"))
    );
}

#[tokio::test]
async fn an_ack_sent_before_the_exit_applies_at_the_exit() {
    let d = daemon().await;
    let mut ws = start_socket(&d, "early", sh("early", "sleep 0.3")).await;
    ws.send(control(json!({"op": "ack"}))).await.unwrap();
    let t = read_all(ws).await;
    assert_eq!(t.exit()["result"]["code"], 0);
    assert_eq!(t.close_code, Some(1000));
    assert_eq!(exec_status(&d, "early").await.0, 404);
}

#[tokio::test]
async fn a_start_socket_closed_without_an_ack_leaves_the_exec_retained() {
    let d = daemon().await;
    let mut ws = start_socket(&d, "kept", sh("kept", "true")).await;
    read_to_exit(&mut ws).await;
    ws.close(None).await.unwrap();
    drop(ws);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (status, info) = exec_status(&d, "kept").await;
    assert_eq!((status, info["state"].as_str()), (200, Some("exited")));
}

#[tokio::test]
async fn an_identical_start_frame_attaches_and_a_different_one_conflicts() {
    let d = daemon().await;
    assert_eq!(d.start(sh("both", "sleep 0.5; printf done")).await.0, 201);

    let ws = start_socket(&d, "both", sh("both", "printf other")).await;
    let t = read_all(ws).await;
    assert_eq!(t.events.len(), 1, "{:?}", t.events);
    let event = &t.events[0];
    assert_eq!(event["event"], "error");
    assert_eq!(event["status"], 409);
    assert_eq!(event["error"]["code"], "E_EXEC_CONFLICT");
    assert_eq!(event["error"]["retryable"], false);
    assert_eq!(t.close_code, Some(1000));

    let mut ws = start_socket(&d, "both", sh("both", "sleep 0.5; printf done")).await;
    ws.send(control(json!({"op": "ack"}))).await.unwrap();
    let t = read_all(ws).await;
    assert_eq!(t.stdout, b"done");
    assert_eq!(t.exit()["result"]["code"], 0);
    assert_eq!(exec_status(&d, "both").await.0, 404);
}

#[tokio::test]
async fn a_start_frame_for_another_id_is_a_bad_request() {
    let d = daemon().await;
    let t = read_all(start_socket(&d, "path", sh("body", "true")).await).await;
    assert_eq!(t.events[0]["status"], 400);
    assert_eq!(t.events[0]["error"]["code"], "E_BAD_REQUEST");
    assert_eq!(exec_status(&d, "body").await.0, 404);
    assert_eq!(exec_status(&d, "path").await.0, 404);
}

#[tokio::test]
async fn a_start_failure_arrives_as_an_error_event() {
    let d = daemon().await;
    let request = json!({"id": "nope", "argv": ["/does/not/exist"]});
    let (http_status, http_body) = d.start(request.clone()).await;
    let t = read_all(start_socket(&d, "nope", request).await).await;
    assert_eq!(t.events[0]["status"], http_status, "{:?}", t.events);
    assert_eq!(t.events[0]["error"]["code"], http_body["code"]);
}

#[tokio::test]
async fn a_start_socket_whose_first_frame_is_not_a_start_is_closed_with_1008() {
    let d = daemon().await;
    let mut ws = d.connect("x", "?start=1").await;
    ws.send(control(json!({"op": "ack"}))).await.unwrap();
    let t = read_all(ws).await;
    assert_eq!(t.close_code, Some(1008));
    assert!(t.events.is_empty());

    let mut ws = d.connect("x", "?start=1").await;
    ws.send(Message::Binary(vec![0u8, b'h', b'i'].into()))
        .await
        .unwrap();
    assert_eq!(read_all(ws).await.close_code, Some(1008));
    assert_eq!(exec_status(&d, "x").await.0, 404);
}

#[tokio::test]
async fn a_start_socket_is_refused_while_the_vm_suspends() {
    let d = daemon().await;
    let hook = "/aws/lambda-microvms/runtime/v1/suspend";
    assert_eq!(d.raw("POST", hook, "{}").await.0, 200);
    let t = read_all(start_socket(&d, "late", sh("late", "true")).await).await;
    assert_eq!(t.events[0]["status"], 503, "{:?}", t.events);
    assert_eq!(t.events[0]["error"]["code"], "E_NOT_READY");
    assert_eq!(t.events[0]["error"]["retryable"], true);
}

#[tokio::test]
async fn an_ack_followed_at_once_by_a_close_still_releases() {
    let d = daemon().await;
    for i in 0..20 {
        let id = format!("quick-{i}");
        let mut ws = start_socket(&d, &id, sh(&id, "true")).await;
        read_to_exit(&mut ws).await;
        ws.send(control(json!({"op": "ack"}))).await.unwrap();
        ws.close(None).await.unwrap();
        drop(ws);
        let deadline = Instant::now() + Duration::from_secs(5);
        while exec_status(&d, &id).await.0 != 404 {
            assert!(Instant::now() < deadline, "{id} was not released");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

// ------------------------------------------------------------ signals, kill, users, retention

fn own_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// The daemon's own user, when the guest's `/etc/passwd` has a row for it.
fn own_passwd_row() -> Option<String> {
    let text = std::fs::read_to_string("/etc/passwd").ok()?;
    text.lines()
        .find(|l| l.split(':').nth(2).and_then(|u| u.parse().ok()) == Some(own_uid()))
        .map(String::from)
}

#[tokio::test]
async fn the_signal_route_checks_its_request_and_its_target() {
    let d = daemon().await;
    d.start(sh("sig", "sleep 30")).await;
    let path = "/v1/exec/sig/signal";
    let (status, body) = d.raw("POST", path, "not json").await;
    assert_eq!((status, body.contains("E_BAD_REQUEST")), (400, true));
    let (status, body) = d.raw("POST", path, r#"{"sig":"SEGV"}"#).await;
    assert_eq!((status, body.contains("unsupported signal")), (400, true));
    let (status, _) = d
        .call("POST", "/v1/exec/nope/signal", json!({"sig": "TERM"}))
        .await;
    assert_eq!(status, 404);
    let (status, info) = d.call("POST", path, json!({"sig": "TERM"})).await;
    assert_eq!(status, 200, "{info}");
    let done = d.wait_done("sig").await;
    assert_eq!(done["result"]["signal"], "TERM");
    // The exec has finished: there is nothing to signal.
    let (status, body) = d.call("POST", path, json!({"sig": "TERM"})).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("E_EXEC_CONFLICT"))
    );
}

#[tokio::test]
async fn kill_of_a_finished_exec_returns_it_and_of_an_unknown_one_is_404() {
    let d = daemon().await;
    d.start(sh("k", "true")).await;
    d.wait_done("k").await;
    let (status, info) = d.call("POST", "/v1/exec/k/kill", Value::Null).await;
    assert_eq!((status, info["state"].as_str()), (200, Some("exited")));
    assert_eq!(
        d.call("POST", "/v1/exec/nope/kill", Value::Null).await.0,
        404
    );
    assert_eq!(
        d.call("POST", "/v1/exec/nope/ack", Value::Null).await.0,
        404
    );
}

#[tokio::test]
async fn an_exec_can_name_the_daemons_own_user_and_never_another_without_root() {
    let d = daemon().await;
    if let Some(row) = own_passwd_row() {
        let mut fields = row.split(':');
        let name = fields.next().unwrap().to_string();
        let home = row.split(':').nth(5).unwrap();
        for who in [name.clone(), own_uid().to_string()] {
            let id = format!("me-{who}");
            let (status, info) = d
                .start(json!({
                    "id": id, "argv": ["/bin/sh", "-c", "printf '%s %s' \"$USER\" \"$HOME\""],
                    "user": who,
                }))
                .await;
            assert_eq!(status, 201, "{info}");
            d.wait_done(&id).await;
            let t = read_all(d.connect(&id, "").await).await;
            assert_eq!(String::from_utf8_lossy(&t.stdout), format!("{name} {home}"));
        }
        // A group the daemon already has needs no privilege either.
        let gid = row.split(':').nth(3).unwrap();
        let (status, info) = d
            .start(json!({"id": "grp", "argv": ["true"], "group": gid}))
            .await;
        assert_eq!(status, 201, "{info}");
    }
    if own_uid() != 0 {
        let (status, body) = d
            .start(json!({"id": "other", "argv": ["true"], "user": "root"}))
            .await;
        assert_eq!(status, 400);
        assert!(
            body["message"].as_str().unwrap().contains("not root"),
            "{body}"
        );
        let (status, body) = d
            .start(json!({"id": "othergroup", "argv": ["true"], "group": "root"}))
            .await;
        assert_eq!(status, 400);
        assert!(
            body["message"].as_str().unwrap().contains("group"),
            "{body}"
        );
    }
    let (status, body) = d
        .start(json!({"id": "nogroup", "argv": ["true"], "group": "no-such-group-x"}))
        .await;
    assert_eq!((status, body["code"].as_str()), (400, Some("E_EXEC_START")));
}

#[tokio::test]
async fn a_default_user_applies_to_execs_that_name_none() {
    let Some(row) = own_passwd_row() else { return };
    let name = row.split(':').next().unwrap().to_string();
    let d = daemon_with(Config {
        default_user: Some(name.clone()),
        ..Config::default()
    })
    .await;
    d.start(json!({"id": "u", "argv": ["/bin/sh", "-c", "printf %s \"$USER\""]}))
        .await;
    d.wait_done("u").await;
    let t = read_all(d.connect("u", "").await).await;
    assert_eq!(String::from_utf8_lossy(&t.stdout), name);
}

#[tokio::test]
async fn a_session_that_does_not_exist_cannot_run_an_exec() {
    let d = daemon().await;
    let (status, body) = d
        .start(json!({"id": "s", "argv": ["true"], "session": "ghost"}))
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("E_SESSION_NOT_FOUND"))
    );
}

#[tokio::test]
async fn finished_execs_past_the_retention_cap_are_evicted_oldest_first() {
    let d = daemon().await;
    let total = lambox_init::exec::RETAIN_MAX + 4;
    for i in 0..total {
        let id = format!("e{i:03}");
        assert_eq!(d.start(sh(&id, "true")).await.0, 201);
        d.wait_done(&id).await;
    }
    let (status, body) = d.call("GET", "/v1/exec/e000", Value::Null).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("E_EXEC_EVICTED"))
    );
    let (status, body) = d.call("POST", "/v1/exec/e001/ack", Value::Null).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("E_EXEC_EVICTED"))
    );
    let last = format!("e{:03}", total - 1);
    assert_eq!(
        d.call("GET", &format!("/v1/exec/{last}"), Value::Null)
            .await
            .0,
        200
    );
    // Starting an evicted id again is allowed and forgets that it was evicted.
    assert_eq!(d.start(sh("e000", "true")).await.0, 201);
    d.wait_done("e000").await;
    assert_eq!(d.call("GET", "/v1/exec/e000", Value::Null).await.0, 200);
}

#[tokio::test]
async fn control_frames_signal_the_process_and_junk_frames_are_ignored() {
    let d = daemon().await;
    d.start(json!({"id": "c", "argv": ["/bin/sh", "-c", "sleep 30"], "stdin": true}))
        .await;
    let mut ws = d.connect("c", "").await;
    for message in [
        Message::Text("a text frame".into()),
        Message::Binary(Vec::new().into()),
        Message::Binary(vec![9u8, 1, 2].into()),
        Message::Binary(vec![5u8, b'{'].into()),
        control(json!({"op": "mystery"})),
        control(json!({"op": "signal", "sig": "SEGV"})),
        control(json!({"op": "signal"})),
        control(json!({"op": "stdin_close"})),
        control(json!({"op": "signal", "sig": "TERM"})),
    ] {
        ws.send(message).await.unwrap();
    }
    let t = read_all(ws).await;
    assert_eq!(t.exit()["result"]["signal"], "TERM");
}

#[tokio::test]
async fn a_client_that_leaves_mid_stream_does_not_stop_the_exec() {
    let d = daemon().await;
    d.start(sh("big", "head -c 3000000 /dev/zero; sleep 1; printf done"))
        .await;
    let mut ws = d.connect("big", "").await;
    let first = ws.next().await.unwrap().unwrap();
    assert!(first.is_binary());
    drop(ws);
    let done = d.wait_done("big").await;
    assert_eq!(done["result"]["code"], 0);
}

#[tokio::test]
async fn a_second_stream_on_a_finished_exec_replays_it() {
    let d = daemon().await;
    d.start(sh("r", "printf hello")).await;
    d.wait_done("r").await;
    let t = read_all(d.connect("r", "").await).await;
    assert_eq!(t.stdout, b"hello");
    let t = read_all(d.connect("r", "?stdout=2").await).await;
    assert_eq!(t.stdout, b"llo");
    // An unknown exec is refused before the upgrade.
    let request = format!("ws://127.0.0.1:{}/v1/exec/nope/stream", d.port)
        .into_client_request()
        .unwrap();
    assert!(tokio_tungstenite::connect_async(request).await.is_err());
}
