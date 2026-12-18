//! More of the daemon client against a real `lambox-init` in this process: sessions (which
//! a daemon that is not root cannot create), readiness, and a stream's own controls.

use std::sync::Arc;
use std::time::Duration;

use lambox::proto::{
    Egress, ErrorCode, ExecResultKind, ExecStartRequest, HomeMode, HomeSpec, SessionAws,
    SessionSpec,
};
use lambox::{Daemon, ExecEvent, Offsets};
use lambox_init::config::Config;
use lambox_init::state::Shared;
use tokio::net::TcpListener;

async fn daemon(started: bool) -> Daemon {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = Config {
        port,
        ..Config::default()
    };
    tokio::spawn(lambox_init::serve(Arc::new(Shared::new(config)), listener));
    if started {
        reqwest::Client::new()
            .post(format!(
                "http://127.0.0.1:{port}/aws/lambda-microvms/runtime/v1/run"
            ))
            .body(serde_json::json!({"microvmId": "m"}).to_string())
            .send()
            .await
            .unwrap();
    }
    Daemon::direct(&format!("http://127.0.0.1:{port}"))
}

fn exec(id: &str, argv: &[&str], stdin: bool) -> ExecStartRequest {
    ExecStartRequest {
        id: id.into(),
        argv: argv.iter().map(|s| s.to_string()).collect(),
        cwd: None,
        env: Default::default(),
        inherit_image_env: false,
        user: None,
        group: None,
        stdin,
        timeout_sec: None,
        kill_grace_sec: None,
        session: None,
    }
}

fn spec() -> SessionSpec {
    SessionSpec {
        user: "agent".into(),
        egress: Egress::Open,
        allow: Vec::new(),
        aws: Some(SessionAws {
            role_arn: "arn:aws:iam::1:role/r".into(),
            policy: None,
            duration_seconds: None,
        }),
        git: Vec::new(),
    }
}

#[tokio::test]
async fn sessions_are_listed_and_a_missing_one_has_its_own_error_code() {
    let d = daemon(true).await;
    assert!(d.session_list().await.unwrap().is_empty());
    assert_eq!(
        d.session_get("nope").await.unwrap_err().code(),
        Some(ErrorCode::SessionNotFound)
    );
    assert_eq!(
        d.session_delete("nope").await.unwrap_err().code(),
        Some(ErrorCode::SessionNotFound)
    );
}

#[tokio::test]
async fn a_session_the_daemon_cannot_create_comes_back_as_its_error() {
    // No `agent` user here, and a daemon that is not root: either way the daemon refuses, with
    // a code, and creates nothing.
    let d = daemon(true).await;
    let e = d.session_put("agent", &spec()).await.unwrap_err();
    assert!(e.code().is_some(), "{e}");
    assert!(d.session_list().await.unwrap().is_empty());
}

#[tokio::test]
async fn wait_ready_gives_up_when_the_daemon_has_not_had_its_run_hook() {
    let d = daemon(false).await;
    let e = d.wait_ready(Duration::ZERO).await.unwrap_err();
    assert_eq!(e.to_string(), "the daemon did not report ready in time");
}

#[tokio::test]
async fn wait_ready_stops_on_an_answer_that_will_not_change() {
    // Nothing answers the protocol on this port: a 404 is final.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for conn in listener.incoming() {
            let mut conn = conn.unwrap();
            let mut buf = [0u8; 2048];
            let _ = conn.read(&mut buf);
            let _ = conn
                .write_all(b"HTTP/1.1 404 X\r\ncontent-length: 2\r\nconnection: close\r\n\r\nno");
        }
    });
    let d = Daemon::direct(&format!("http://127.0.0.1:{port}"));
    let e = d.wait_ready(Duration::from_secs(5)).await.unwrap_err();
    assert!(e.to_string().starts_with("HTTP 404"), "{e}");
}

#[tokio::test]
async fn a_stream_takes_signals_and_stdin_end_and_reports_the_signal() {
    let d = daemon(true).await;
    d.exec_start(&exec("sig", &["sleep", "30"], true))
        .await
        .unwrap();
    let mut stream = d.exec_stream("sig", Offsets::default()).await.unwrap();
    stream.signal("TERM").await.unwrap();
    let result = loop {
        match tokio::time::timeout(Duration::from_secs(20), stream.next())
            .await
            .unwrap()
            .unwrap()
        {
            Some(ExecEvent::Exit(r)) => break r,
            Some(_) => {}
            None => panic!("the stream ended without a result"),
        }
    };
    assert_eq!(result.kind, ExecResultKind::Signaled);
    assert_eq!(result.signal.as_deref(), Some("TERM"));
    stream.ack().await.unwrap();
}

#[tokio::test]
async fn an_unknown_exec_has_no_stream() {
    let d = daemon(true).await;
    let e = d
        .exec_stream("missing", Offsets::default())
        .await
        .err()
        .unwrap();
    assert_eq!(e.code(), Some(ErrorCode::ExecNotFound), "{e}");
}

#[tokio::test]
async fn a_vm_has_no_home_until_one_is_set_up_and_a_bad_spec_is_refused() {
    let d = daemon(true).await;
    assert_eq!(
        d.home_get().await.unwrap_err().code(),
        Some(ErrorCode::FsNotFound)
    );
    assert_eq!(
        d.home_flush().await.unwrap_err().code(),
        Some(ErrorCode::FsNotFound)
    );
    let spec = HomeSpec {
        fs: "not-a-file-system".into(),
        ap: None,
        home_id: "crew".into(),
        path: "/srv/home".into(),
        mode: HomeMode::Auto,
        auto_threshold_bytes: None,
        mount_path: None,
        state_dir: None,
        exclude: Vec::new(),
        flush_interval_seconds: None,
        keep_generations: None,
    };
    assert_eq!(
        d.home_put(&spec).await.unwrap_err().code(),
        Some(ErrorCode::BadRequest)
    );
}
