//! The error contract and `--json` output of the `lbx` binary: which exit status and error
//! object each failure gets, and what every command prints to stdout with `--json`.
#![cfg(target_os = "linux")]

mod support;

use serde_json::Value;
use support::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The error object on stderr: exactly one line, a JSON object with the documented keys.
fn error_object(out: &Output) -> Value {
    let lines: Vec<&str> = out.stderr.lines().collect();
    assert_eq!(lines.len(), 1, "one error line on stderr: {}", out.stderr);
    let v: Value = serde_json::from_str(lines[0]).expect("stderr is the error object");
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["code", "event", "exitCode", "hint", "message", "retryable"]
    );
    assert_eq!(v["event"], "error");
    assert_eq!(v["exitCode"], out.code);
    assert!(v["retryable"].is_boolean() && v["message"].is_string());
    v
}

/// A control plane that answers every call with one error.
fn failing(status: u16, code: &'static str, message: &'static str) -> Stub {
    Stub::start(move |_| Resp::error(status, code, message))
}

/// `lbx --json get m-1`, without the SDK's own retries.
async fn get_fails(cp: &Stub) -> Output {
    lbx(cp, &["--json", "get", "m-1"])
        .env("AWS_MAX_ATTEMPTS", "1")
        .run()
        .await
}

// ------------------------------------------------------------------ AWS errors

#[tokio::test(flavor = "multi_thread")]
async fn aws_errors_get_their_code_exit_status_and_retry_advice() {
    // (status, service code, lbx code, exit, retryable), as the service sends them.
    let table = [
        (403, "AccessDeniedException", "E_ACCESS_DENIED", 4, false),
        (400, "ThrottlingException", "E_THROTTLED", 5, true),
        (429, "TooManyRequestsException", "E_THROTTLED", 5, true),
        (404, "ResourceNotFoundException", "E_NOT_FOUND", 6, false),
        (403, "ExpiredTokenException", "E_BAD_CREDENTIALS", 3, false),
        (
            403,
            "UnrecognizedClientException",
            "E_BAD_CREDENTIALS",
            3,
            false,
        ),
        (500, "InternalServerException", "E_PLATFORM", 8, true),
        (503, "ServiceUnavailableException", "E_PLATFORM", 8, true),
        (400, "ValidationException", "E_AWS", 1, false),
    ];
    for (status, service_code, code, exit, retryable) in table {
        let cp = failing(status, service_code, "the message");
        let out = get_fails(&cp).await;
        assert_eq!(out.stdout, "", "stdout is for results only: {service_code}");
        assert_eq!(out.code, exit, "{service_code}: {}", out.stderr);
        let v = error_object(&out);
        assert_eq!(v["code"], code, "{service_code}");
        assert_eq!(v["retryable"], retryable, "{service_code}");
        assert_eq!(v["message"], format!("{service_code}: the message"));
        // A class with advice names it; a plain AWS error has none.
        assert_eq!(v["hint"].is_string(), code != "E_AWS", "{service_code}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn without_json_the_error_and_its_hint_go_to_stderr() {
    let cp = failing(403, "AccessDeniedException", "not allowed");
    let out = lbx(&cp, &["get", "m-1"])
        .env("AWS_MAX_ATTEMPTS", "1")
        .run()
        .await;
    assert_eq!((out.code, out.stdout.as_str()), (4, ""));
    let lines: Vec<&str> = out.stderr.lines().collect();
    assert_eq!(lines[0], "lbx: AccessDeniedException: not allowed");
    assert!(lines[1].starts_with("lbx: hint: "), "{}", out.stderr);
    assert_eq!(lines.len(), 2);
    // The output-mode variable has the same effect as the flag.
    let out = lbx(&cp, &["get", "m-1"])
        .env("AWS_MAX_ATTEMPTS", "1")
        .env("LAMBOX_OUTPUT_MODE", "json")
        .run()
        .await;
    assert_eq!(error_object(&out)["code"], "E_ACCESS_DENIED");
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_credentials_exit_3_with_a_hint_to_fix_them() {
    let cp = failing(500, "never", "reached");
    let out = lbx(&cp, &["--json", "list"])
        .without("AWS_ACCESS_KEY_ID")
        .without("AWS_SECRET_ACCESS_KEY")
        .run()
        .await;
    assert_eq!((out.code, out.stdout.as_str()), (3, ""), "{}", out.stderr);
    let v = error_object(&out);
    assert_eq!(
        (v["code"].as_str(), v["retryable"].as_bool()),
        (Some("E_NO_CREDENTIALS"), Some(false))
    );
    assert!(v["hint"].as_str().unwrap().contains("aws sso login"));
    assert!(cp.requests().is_empty(), "nothing was sent");
}

// ----------------------------------------------------------------- not found

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_vm_image_or_file_exits_6() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    // The service has no such VM (the stand-in answers 404 ResourceNotFoundException).
    let out = get_fails(&cp_without_vms()).await;
    assert_eq!(out.code, 6, "{}", out.stderr);
    assert_eq!(error_object(&out)["code"], "E_NOT_FOUND");
    // No image of that name.
    let out = lbx(&cp, &["--json", "run", "nope", "--no-wait"])
        .run()
        .await;
    assert_eq!(out.code, 6, "{}", out.stderr);
    let v = error_object(&out);
    assert_eq!(v["code"], "E_NOT_FOUND");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("no MicroVM image named")
    );
    // A path that is not in the VM, and a local one that does not exist.
    let local = scratch("nf");
    let out = lbx(
        &cp,
        &[
            "--json",
            "cp",
            "m-1:/no/such/file",
            &local.join("x").display().to_string(),
        ],
    )
    .run()
    .await;
    assert_eq!(out.code, 6, "{}", out.stderr);
    assert_eq!(error_object(&out)["code"], "E_NOT_FOUND");
    let out = lbx(
        &cp,
        &[
            "--json",
            "cp",
            &local.join("absent").display().to_string(),
            "m-1:/tmp/x",
        ],
    )
    .run()
    .await;
    assert_eq!(out.code, 6, "{}", out.stderr);
}

fn cp_without_vms() -> Stub {
    Stub::start(|_| Resp::error(404, "ResourceNotFoundException", "MicroVM not found: m-1"))
}

// ----------------------------------------------------------- daemon errors

#[tokio::test(flavor = "multi_thread")]
async fn daemon_errors_keep_their_code_and_the_daemons_retry_advice() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    // The program cannot be started: the daemon's E_EXEC_START, not retryable.
    let out = lbx(&cp, &["--json", "exec", "m-1", "--", "/no/such/program"])
        .run()
        .await;
    assert_eq!(out.code, 1, "{}", out.stderr);
    let v = error_object(&out);
    assert_eq!(
        (v["code"].as_str(), v["retryable"].as_bool()),
        (Some("E_EXEC_START"), Some(false))
    );
    assert_eq!(out.stdout, "");
    // A missing parent directory: E_FS_NOT_FOUND is a not-found.
    let local = scratch("daemon-err");
    std::fs::write(local.join("f"), "x").unwrap();
    let to = format!("m-1:{}/new/f", local.display());
    let out = lbx(
        &cp,
        &["--json", "cp", &local.join("f").display().to_string(), &to],
    )
    .run()
    .await;
    assert_eq!(out.code, 6, "{}", out.stderr);
    assert_eq!(error_object(&out)["code"], "E_FS_NOT_FOUND");
}

// ------------------------------------------------------------------- usage

#[tokio::test(flavor = "multi_thread")]
async fn usage_errors_exit_2_and_are_json_when_asked() {
    let cp = failing(500, "never", "reached");
    for args in [
        &["--json", "exec"][..],
        &["exec", "--json"][..],
        &["--json", "nosuchcommand"][..],
        &["--json", "get"][..],
        &["--json", "--no-such-flag", "list"][..],
    ] {
        let out = lbx(&cp, args).run().await;
        assert_eq!(
            (out.code, out.stdout.as_str()),
            (2, ""),
            "{args:?}: {}",
            out.stderr
        );
        let v = error_object(&out);
        assert_eq!(
            (v["code"].as_str(), v["retryable"].as_bool()),
            (Some("E_USAGE"), Some(false)),
            "{args:?}"
        );
        assert!(
            v["message"].as_str().unwrap().contains("error:"),
            "{args:?}"
        );
    }
    // The environment variable asks for JSON too.
    let out = lbx(&cp, &["get"])
        .env("LAMBOX_OUTPUT_MODE", "json")
        .run()
        .await;
    assert_eq!(error_object(&out)["code"], "E_USAGE");
    // Without --json: clap's own text, same status.
    let out = lbx(&cp, &["get"]).run().await;
    assert_eq!((out.code, out.stdout.as_str()), (2, ""));
    assert!(out.stderr.starts_with("error: "), "{}", out.stderr);
    // A bad value after the command is a usage error from lbx itself.
    let vm = fake_vm::start(None).await;
    let working = control_plane(vm.endpoint());
    let out = lbx(
        &working,
        &["--json", "exec", "m-1", "-e", "NOEQUALS", "--", "true"],
    )
    .run()
    .await;
    assert_eq!(out.code, 2, "{}", out.stderr);
    assert_eq!(error_object(&out)["code"], "E_USAGE");
    // Help and version are not errors.
    for args in [
        &["--help"][..],
        &["--version"][..],
        &["--json", "exec", "--help"][..],
    ] {
        let out = lbx(&cp, args).run().await;
        assert_eq!(out.code, 0, "{args:?}: {}", out.stderr);
        assert!(!out.stdout.is_empty() && out.stderr.is_empty(), "{args:?}");
    }
    assert!(cp.requests().is_empty());
}

// ------------------------------------------------------------- --json shapes

/// Every stdout line is a JSON object, and there is at least one.
fn lines(out: &Output) -> Vec<Value> {
    assert!(!out.stdout.is_empty(), "no stdout; stderr: {}", out.stderr);
    out.stdout
        .lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap_or_else(|e| panic!("{l:?}: {e}"));
            assert!(v.is_object(), "{l}");
            v
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn exec_json_streams_events_and_passes_the_remote_status_through() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let out = lbx(
        &cp,
        &[
            "--json",
            "exec",
            "m-1",
            "--",
            "sh",
            "-c",
            "echo out; echo err >&2; exit 3",
        ],
    )
    .run()
    .await;
    assert_eq!(out.code, 3, "{}", out.stderr);
    let events = lines(&out);
    let data = |name: &str| -> String {
        events
            .iter()
            .filter(|e| e["event"] == name)
            .map(|e| e["data"].as_str().unwrap())
            .collect()
    };
    assert_eq!(
        (data("stdout").as_str(), data("stderr").as_str()),
        ("out\n", "err\n")
    );
    assert_eq!(
        events.last().unwrap(),
        &serde_json::json!({"event": "exit", "kind": "exited", "code": 3, "signal": null,
            "stdoutBytes": 4, "stderrBytes": 4, "truncated": false, "exitCode": 3})
    );
    assert!(
        !out.stderr.contains("err"),
        "the remote stderr is an event, not raw: {}",
        out.stderr
    );
    // The timeout status is 124 and the event says why.
    let out = lbx(
        &cp,
        &[
            "--json",
            "exec",
            "m-1",
            "--timeout",
            "1",
            "--",
            "sleep",
            "30",
        ],
    )
    .run()
    .await;
    assert_eq!(out.code, 124, "{}", out.stderr);
    let exit = lines(&out).pop().unwrap();
    assert_eq!(
        (exit["kind"].as_str(), exit["exitCode"].as_i64()),
        (Some("timeout"), Some(124))
    );
    // A remote status that looks like one of lbx's own is still the remote's.
    let out = lbx(&cp, &["--json", "exec", "m-1", "--", "sh", "-c", "exit 6"])
        .run()
        .await;
    assert_eq!(out.code, 6);
    let exit = lines(&out).pop().unwrap();
    assert_eq!(
        (exit["event"].as_str(), exit["code"].as_i64()),
        (Some("exit"), Some(6))
    );
    assert_eq!(out.stderr, "", "no lbx error object for a remote failure");
}

#[tokio::test(flavor = "multi_thread")]
async fn cp_json_reports_what_was_copied() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let local = scratch("cp-json");
    let remote = scratch("cp-json-remote");
    std::fs::write(local.join("a.txt"), "alpha").unwrap();
    std::fs::create_dir_all(local.join("tree")).unwrap();
    std::fs::write(local.join("tree/b.txt"), "beta").unwrap();
    let to = format!("m-1:{}/a.txt", remote.display());
    let src = local.join("a.txt").display().to_string();
    let out = lbx(&cp, &["--json", "cp", &src, &to]).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let v = &lines(&out)[0];
    assert_eq!(
        (
            v["event"].as_str(),
            v["direction"].as_str(),
            v["source"].as_str(),
            v["bytes"].as_u64()
        ),
        (Some("copied"), Some("upload"), Some(src.as_str()), Some(5))
    );
    assert_eq!(v["target"], format!("{}/a.txt", remote.display()));
    assert!(v["seconds"].is_f64() && v["members"].is_null());
    // A directory reports its archive members.
    let to = format!("m-1:{}/", remote.display());
    let out = lbx(
        &cp,
        &[
            "--json",
            "cp",
            &local.join("tree").display().to_string(),
            &to,
        ],
    )
    .run()
    .await;
    let v = &lines(&out)[0];
    assert!(v["members"].as_u64().unwrap() >= 1, "{v}");
    assert_eq!(out.stdout.lines().count(), 1);
    // Download.
    let from = format!("m-1:{}/a.txt", remote.display());
    let dest = local.join("back.txt").display().to_string();
    let out = lbx(&cp, &["--json", "cp", &from, &dest]).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let v = &lines(&out)[0];
    assert_eq!(
        (
            v["direction"].as_str(),
            v["target"].as_str(),
            v["bytes"].as_u64()
        ),
        (Some("download"), Some(dest.as_str()), Some(5))
    );
    // Without --json, stdout stays empty as before.
    let out = lbx(&cp, &["cp", &from, &dest]).run().await;
    assert_eq!(out.stdout, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn suspend_resume_and_terminate_json_name_the_vm_and_the_state_waited_for() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let cases: [(&[&str], &str, Option<&str>); 5] = [
        (&["suspend", "m-1", "--wait"], "suspend", Some("SUSPENDED")),
        (&["resume", "m-1", "--wait"], "resume", Some("RUNNING")),
        (&["suspend", "m-1"], "suspend", None),
        (&["resume", "m-1"], "resume", None),
        (&["terminate", "m-1"], "terminate", None),
    ];
    for (args, event, state) in cases {
        let mut argv = vec!["--json"];
        argv.extend(args);
        let out = lbx(&cp, &argv).run().await;
        assert_eq!(out.code, 0, "{args:?}: {}", out.stderr);
        assert_eq!(
            lines(&out),
            [serde_json::json!({"event": event, "microvmId": "m-1",
                "waited": state.is_some(), "state": state})],
            "{args:?}"
        );
    }
    // Without --json they print nothing, as before.
    let out = lbx(&cp, &["terminate", "m-1"]).run().await;
    assert_eq!(out.stdout, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn port_forward_json_prints_the_listening_address_first() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let mut child = lbx(&cp, &["--json", "port-forward", "m-1", "0:5432"]).spawn();
    let mut stdout = std::io::BufReader::new(child.take_stdout());
    let mut line = String::new();
    tokio::task::block_in_place(|| std::io::BufRead::read_line(&mut stdout, &mut line).unwrap());
    let v: Value = serde_json::from_str(&line).expect(&line);
    let port = v["port"].as_u64().unwrap();
    assert_ne!(port, 0, "the chosen port, not the 0 asked for");
    assert_eq!(
        v,
        serde_json::json!({"event": "listening", "microvmId": "m-1",
            "local": format!("127.0.0.1:{port}"), "port": port, "remote": 5432})
    );
    // The address is live.
    let mut conn = tokio::net::TcpStream::connect(("127.0.0.1", port as u16))
        .await
        .unwrap();
    let _ = conn.write_all(b"x").await;
    let _ = conn.read(&mut [0u8; 1]).await;
    child.signal("TERM");
    assert_eq!(tokio::task::block_in_place(|| child.wait_code()), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn existing_json_shapes_are_unchanged() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let out = lbx(&cp, &["--json", "run", "demo"]).run().await;
    let v = &lines(&out)[0];
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["endpoint", "event", "image", "logicalId", "microvmId"]
    );
    let out = lbx(&cp, &["--json", "get", "m-1"]).run().await;
    let mut keys: Vec<String> = lines(&out)[0]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "endpoint",
            "executionRoleArn",
            "imageArn",
            "imageVersion",
            "microvmId",
            "startedAt",
            "state",
            "stateReason"
        ]
    );
    let out = lbx(&cp, &["--json", "list"]).run().await;
    assert_eq!(lines(&out)[0]["microvmId"], "m-1");
    let out = lbx(&cp, &["--json", "health", "m-1"]).run().await;
    assert_eq!(lines(&out)[0]["proto"], 1);
}
