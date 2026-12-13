//! The SDK's daemon client against a real lambox-init in this process (no platform in front).

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use lambox::proto::DaemonState;
use lambox::proto::{ErrorCode, ExecResultKind, ExecStartRequest};
use lambox::{Daemon, ExecEvent, Offsets, UploadOptions};
use lambox_init::config::Config;
use lambox_init::state::Shared;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// A daemon in this process that has not had its run hook yet, and its port.
async fn unstarted() -> (Daemon, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = Config {
        port,
        ..Config::default()
    };
    tokio::spawn(lambox_init::serve(Arc::new(Shared::new(config)), listener));
    (Daemon::direct(&format!("http://127.0.0.1:{port}")), port)
}

/// Send the platform's run hook, as it does when a VM starts.
async fn start(port: u16) {
    let response = reqwest::Client::new()
        .post(format!(
            "http://127.0.0.1:{port}/aws/lambda-microvms/runtime/v1/run"
        ))
        .body(serde_json::json!({"microvmId": "m", "runHookPayload": "the app's"}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

/// A started daemon and an SDK client for it.
async fn daemon() -> Daemon {
    let (d, port) = unstarted().await;
    start(port).await;
    d
}

fn exec(id: &str, argv: &[&str]) -> ExecStartRequest {
    ExecStartRequest {
        id: id.into(),
        argv: argv.iter().map(|s| s.to_string()).collect(),
        cwd: None,
        env: Default::default(),
        inherit_image_env: false,
        user: None,
        group: None,
        stdin: false,
        timeout_sec: None,
        kill_grace_sec: None,
        session: None,
    }
}

#[derive(Debug)]
struct Collected {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    code: Option<i32>,
    kind: Option<ExecResultKind>,
}

async fn follow(d: &Daemon, id: &str) -> Collected {
    let mut follower = d.exec_follow(id);
    let mut c = Collected {
        stdout: Vec::new(),
        stderr: Vec::new(),
        code: None,
        kind: None,
    };
    while let Some(event) = tokio::time::timeout(Duration::from_secs(20), follower.next())
        .await
        .unwrap()
        .unwrap()
    {
        match event {
            ExecEvent::Stdout(b) => c.stdout.extend_from_slice(&b),
            ExecEvent::Stderr(b) => c.stderr.extend_from_slice(&b),
            ExecEvent::Exit(r) => {
                c.code = r.code;
                c.kind = Some(r.kind);
                break;
            }
            ExecEvent::Gap { .. } => {}
        }
    }
    c
}

#[tokio::test]
async fn wait_ready_waits_for_the_run_hook() {
    let (d, port) = unstarted().await;
    assert_eq!(d.health().await.unwrap().state, DaemonState::Waiting);
    let waiter = tokio::spawn({
        let d = d.clone();
        async move { d.wait_ready(Duration::from_secs(10)).await }
    });
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!waiter.is_finished(), "ready before the run hook");
    start(port).await;
    let health = waiter.await.unwrap().unwrap();
    assert_eq!(health.features, ["exec", "fs", "tcp", "exec-start-stream"]);
}

#[tokio::test]
async fn an_exec_is_followed_to_its_exit_and_a_stream_resumes_from_offsets() {
    let d = daemon().await;
    d.exec_start(&exec(
        "a",
        &["/bin/sh", "-c", "printf hello; printf oops >&2; exit 4"],
    ))
    .await
    .unwrap();
    let c = follow(&d, "a").await;
    assert_eq!(
        (c.stdout.as_slice(), c.stderr.as_slice(), c.code),
        (&b"hello"[..], &b"oops"[..], Some(4))
    );
    // A second stream from an offset gets only the rest.
    let mut stream = d
        .exec_stream(
            "a",
            Offsets {
                stdout: 3,
                stderr: 4,
            },
        )
        .await
        .unwrap();
    let mut rest = Vec::new();
    while let Some(event) = stream.next().await.unwrap() {
        match event {
            ExecEvent::Stdout(b) => rest.extend_from_slice(&b),
            ExecEvent::Exit(_) => break,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(rest, b"lo");
    // Starting the same exec again is the same exec, so a retried start is harmless.
    assert_eq!(
        d.exec_start(&exec(
            "a",
            &["/bin/sh", "-c", "printf hello; printf oops >&2; exit 4"]
        ))
        .await
        .unwrap()
        .id,
        "a"
    );
    d.exec_ack("a").await.unwrap();
    assert_eq!(
        d.exec_get("a").await.unwrap_err().code(),
        Some(ErrorCode::ExecNotFound)
    );
}

#[tokio::test]
async fn stdin_goes_through_the_follower_stream() {
    let d = daemon().await;
    let mut request = exec("cat", &["cat"]);
    request.stdin = true;
    d.exec_start(&request).await.unwrap();
    let mut follower = d.exec_follow("cat");
    let stream = follower.stream().await.unwrap();
    stream.send_stdin(b"typed input").await.unwrap();
    stream.close_stdin().await.unwrap();
    let mut out = Vec::new();
    while let Some(event) = follower.next().await.unwrap() {
        match event {
            ExecEvent::Stdout(b) => out.extend_from_slice(&b),
            ExecEvent::Exit(r) => {
                assert_eq!(r.code, Some(0));
                break;
            }
            _ => {}
        }
    }
    assert_eq!(out, b"typed input");
}

#[tokio::test]
async fn kill_and_timeout_results_come_back_typed() {
    let d = daemon().await;
    let mut slow = exec("slow", &["sleep", "30"]);
    slow.timeout_sec = Some(1);
    slow.kill_grace_sec = Some(1);
    d.exec_start(&slow).await.unwrap();
    assert_eq!(follow(&d, "slow").await.kind, Some(ExecResultKind::Timeout));
    d.exec_start(&exec("k", &["sleep", "30"])).await.unwrap();
    d.exec_kill("k").await.unwrap();
    assert_eq!(follow(&d, "k").await.kind, Some(ExecResultKind::Killed));
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("lambox-sdk-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn files_and_tar_round_trip() {
    let d = daemon().await;
    let dir = scratch("files");
    let target = dir.join("sub/file.bin");
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 253) as u8).collect();
    let options = UploadOptions {
        mode: Some(0o600),
        mkdirs: true,
        user: None,
    };
    let written = d
        .upload(target.to_str().unwrap(), data.clone().into(), &options)
        .await
        .unwrap();
    assert_eq!(written.size, data.len() as u64);
    let stat = d.stat(target.to_str().unwrap()).await.unwrap();
    assert_eq!(stat.mode.as_deref(), Some("0600"));
    let (len, mut body) = d.download(target.to_str().unwrap()).await.unwrap();
    assert_eq!(len, Some(data.len() as u64));
    let mut got = Vec::new();
    while let Some(chunk) = body.next().await {
        got.extend_from_slice(&chunk.unwrap());
    }
    assert!(got == data);

    // Tar the directory down, then up somewhere else.
    let mut tar_bytes = Vec::new();
    let mut stream = d.tar_download(dir.to_str().unwrap()).await.unwrap();
    while let Some(chunk) = stream.next().await {
        tar_bytes.extend_from_slice(&chunk.unwrap());
    }
    let copy = scratch("files-copy");
    let result = d
        .tar_upload(copy.to_str().unwrap(), tar_bytes.into(), false, None)
        .await
        .unwrap();
    assert_eq!((result.members, result.bytes), (2, data.len() as u64));
    assert!(std::fs::read(copy.join("sub/file.bin")).unwrap() == data);

    let missing = d.stat(dir.join("nope").to_str().unwrap()).await.unwrap();
    assert!(!missing.exists);
    let err = d
        .download(dir.join("nope").to_str().unwrap())
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), Some(ErrorCode::FsNotFound));
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(copy);
}

#[tokio::test]
async fn a_tunnel_relays_a_local_connection_to_a_guest_port() {
    let d = daemon().await;
    // The guest service: upper-cases what it reads, then closes.
    let service = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service_port = service.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut s, _) = service.accept().await.unwrap();
        let mut input = Vec::new();
        s.read_to_end(&mut input).await.unwrap();
        s.write_all(&input.to_ascii_uppercase()).await.unwrap();
    });
    // What `lbx port-forward` does for each local connection.
    let local = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_port = local.local_addr().unwrap().port();
    let relay_daemon = d.clone();
    let relay = tokio::spawn(async move {
        let (conn, _) = local.accept().await.unwrap();
        relay_daemon
            .tcp_open(service_port)
            .await
            .unwrap()
            .relay(conn)
            .await
    });
    let mut user = TcpStream::connect(("127.0.0.1", local_port)).await.unwrap();
    user.write_all(b"through the tunnel").await.unwrap();
    user.shutdown().await.unwrap();
    let mut answer = Vec::new();
    user.read_to_end(&mut answer).await.unwrap();
    assert_eq!(answer, b"THROUGH THE TUNNEL");
    let (sent, received) = relay.await.unwrap().unwrap();
    assert_eq!((sent, received), (18, 18));

    let err = d.tcp_open(1).await.err().unwrap();
    assert_eq!(err.code(), Some(ErrorCode::TcpConnect));
    assert!(err.retryable());
}

// ------------------------------------------------------------------------- exec_run

/// Run to the exit through `exec_run`, then ack.
async fn run_and_ack(d: &Daemon, request: &ExecStartRequest) -> lambox::Result<Collected> {
    let mut follower = d.exec_run(request).await?;
    let mut c = Collected {
        stdout: Vec::new(),
        stderr: Vec::new(),
        code: None,
        kind: None,
    };
    while let Some(event) = tokio::time::timeout(Duration::from_secs(20), follower.next())
        .await
        .unwrap()?
    {
        match event {
            ExecEvent::Stdout(b) => c.stdout.extend_from_slice(&b),
            ExecEvent::Stderr(b) => c.stderr.extend_from_slice(&b),
            ExecEvent::Exit(r) => {
                c.code = r.code;
                c.kind = Some(r.kind);
                break;
            }
            ExecEvent::Gap { .. } => {}
        }
    }
    assert!(follower.next().await?.is_none(), "nothing after the exit");
    follower.ack().await?;
    Ok(c)
}

/// The same checks on both paths: the one-request exec and the three-request fallback.
async fn exec_run_on(serves: bool) {
    let d = daemon().await;
    assert!(d.serves_exec_start_stream().await.unwrap());
    d.set_exec_start_stream(Some(serves));

    let c = run_and_ack(
        &d,
        &exec(
            "r",
            &["/bin/sh", "-c", "printf out; printf err >&2; exit 5"],
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        (c.stdout.as_slice(), c.stderr.as_slice()),
        (&b"out"[..], &b"err"[..])
    );
    assert_eq!(c.code, Some(5));
    assert_eq!(
        d.exec_get("r").await.unwrap_err().code(),
        Some(ErrorCode::ExecNotFound),
        "the ack released it"
    );

    // A start failure is the same error on both paths.
    let failure = run_and_ack(&d, &exec("bad", &["/does/not/exist"]))
        .await
        .unwrap_err();
    match failure {
        lambox::Error::Api { status, error } => {
            assert_eq!((status, error.code), (400, ErrorCode::ExecStart));
        }
        other => panic!("not an API error: {other}"),
    }

    // A different request for a running id conflicts on both paths.
    d.exec_start(&exec("busy", &["sleep", "5"])).await.unwrap();
    let conflict = run_and_ack(&d, &exec("busy", &["sleep", "6"]))
        .await
        .unwrap_err();
    assert_eq!(conflict.code(), Some(ErrorCode::ExecConflict));
    d.exec_kill("busy").await.unwrap();

    // stdin goes through the follower's stream.
    let mut request = exec("in", &["cat"]);
    request.stdin = true;
    let mut follower = d.exec_run(&request).await.unwrap();
    let stream = follower.stream().await.unwrap();
    stream.send_stdin(b"typed").await.unwrap();
    stream.close_stdin().await.unwrap();
    let mut out = Vec::new();
    while let Some(event) = follower.next().await.unwrap() {
        match event {
            ExecEvent::Stdout(b) => out.extend_from_slice(&b),
            ExecEvent::Exit(r) => {
                assert_eq!(r.code, Some(0));
                break;
            }
            _ => {}
        }
    }
    assert_eq!(out, b"typed");
    follower.ack().await.unwrap();
    assert_eq!(
        d.exec_get("in").await.unwrap_err().code(),
        Some(ErrorCode::ExecNotFound)
    );
}

#[tokio::test]
async fn exec_run_starts_on_the_stream_socket() {
    exec_run_on(true).await;
}

#[tokio::test]
async fn exec_run_falls_back_to_three_requests() {
    exec_run_on(false).await;
}

#[tokio::test]
async fn a_new_handle_learns_the_feature_from_health() {
    let d = daemon().await;
    let c = run_and_ack(&d, &exec("h", &["true"])).await.unwrap();
    assert_eq!(c.code, Some(0));
    assert!(d.serves_exec_start_stream().await.unwrap());
}

#[tokio::test]
async fn a_start_over_the_exec_limit_is_retried_on_both_paths() {
    for serves in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let config = Config {
            port,
            exec_max: 1,
            ..Config::default()
        };
        tokio::spawn(lambox_init::serve(Arc::new(Shared::new(config)), listener));
        start(port).await;
        let d = Daemon::direct(&format!("http://127.0.0.1:{port}"));
        d.set_exec_start_stream(Some(serves));
        d.exec_start(&exec("first", &["sleep", "1"])).await.unwrap();
        let started = std::time::Instant::now();
        let c = run_and_ack(&d, &exec("second", &["true"])).await.unwrap();
        assert_eq!(c.code, Some(0), "serves={serves}");
        assert!(
            started.elapsed() >= Duration::from_millis(500),
            "serves={serves}"
        );
    }
}

#[tokio::test]
async fn a_failed_start_is_still_reported_after_stdin_hits_the_closed_socket() {
    let d = daemon().await;
    let mut request = exec("nostart", &["/does/not/exist"]);
    request.stdin = true;
    let mut follower = d.exec_run(&request).await.unwrap();
    // The daemon sends the error event and closes; keep writing until a send fails.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while follower
        .stream()
        .await
        .unwrap()
        .send_stdin(b"x")
        .await
        .is_ok()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the socket never closed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let error = follower.next().await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::ExecStart), "{error}");
}

#[tokio::test]
async fn a_port_outside_the_allow_list_is_refused_at_once_and_is_not_retryable() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let allowed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let allowed_port = allowed.local_addr().unwrap().port();
    let config = Config {
        port,
        tcp_allowed_ports: Some(vec![(allowed_port, allowed_port)]),
        ..Config::default()
    };
    tokio::spawn(lambox_init::serve(Arc::new(Shared::new(config)), listener));
    start(port).await;
    let d = Daemon::direct(&format!("http://127.0.0.1:{port}"));

    let started = std::time::Instant::now();
    let err = d.tcp_open(1).await.err().unwrap();
    assert_eq!(err.code(), Some(ErrorCode::TcpPortDenied), "{err}");
    assert!(!err.retryable());
    assert!(started.elapsed() < Duration::from_secs(5), "retried");
    assert!(d.tcp_open(allowed_port).await.is_ok());
}
