//! `lbx run` and `lbx exec`: the binary against a local stand-in for the control plane and a
//! real `lambox-init` in this process.
#![cfg(target_os = "linux")]

mod support;

use support::*;

fn run_request(cp: &Stub) -> serde_json::Value {
    cp.requests()
        .into_iter()
        .find(|r| r.method == "POST" && r.path == format!("{API}/microvms"))
        .expect("a RunMicrovm request")
        .json()
}

#[tokio::test(flavor = "multi_thread")]
async fn run_starts_a_vm_waits_for_its_daemon_and_prints_the_id() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let out = lbx(
        &cp,
        &[
            "run",
            "demo",
            "--payload",
            "{\"a\":1}",
            "--idle-timeout",
            "60",
            "--suspended-for",
            "30",
            "--no-auto-resume",
            "--max-duration",
            "600",
            "--egress-connector",
            "arn:nc",
            "--execution-role",
            "arn:aws:iam::1:role/r",
        ],
    )
    .run()
    .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.stdout.trim(), "m-1");
    assert!(out.stderr.contains("Waiting for m-1"), "{}", out.stderr);
    assert!(out.stderr.contains("Ready: lambox-init"), "{}", out.stderr);
    let sent = run_request(&cp);
    assert_eq!(sent["imageIdentifier"], image_arn("demo"));
    assert_eq!(sent["runHookPayload"], "{\"a\":1}");
    assert_eq!(sent["idlePolicy"]["maxIdleDurationSeconds"], 60);
    assert_eq!(sent["idlePolicy"]["autoResumeEnabled"], false);
    assert_eq!(sent["maximumDurationInSeconds"], 600);
    assert_eq!(sent["egressNetworkConnectors"][0], "arn:nc");
    assert_eq!(sent["executionRoleArn"], "arn:aws:iam::1:role/r");
}

#[tokio::test(flavor = "multi_thread")]
async fn run_in_json_mode_prints_one_event_and_no_wait_skips_the_daemon() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let out = lbx(&cp, &["--json", "run", "demo"]).run().await;
    let v = &out.json_lines()[0];
    assert_eq!(
        (v["event"].as_str(), v["microvmId"].as_str()),
        (Some("ready"), Some("m-1"))
    );
    assert_eq!(v["image"], "demo");
    let out = lbx(&cp, &["--json", "run", "demo", "--no-wait"])
        .run()
        .await;
    assert_eq!(out.json_lines()[0]["event"], "started");
    let out = lbx(&cp, &["run", "demo", "--no-wait"]).run().await;
    assert_eq!(out.stdout.trim(), "m-1");
    assert!(!out.stderr.contains("Waiting"), "{}", out.stderr);
}

/// Start `lbx run` against a VM whose daemon never answers, wait until it is waiting, and
/// stop it with SIGTERM as SAM CLI does. Returns its status, stdout and the rest of stderr.
fn run_stopped_while_waiting(args: &[&str]) -> (Option<i32>, String, String) {
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", dead.local_addr().unwrap());
    drop(dead);
    let cp = control_plane(endpoint);
    let mut child = lbx(&cp, args).spawn();
    let mut err = std::io::BufReader::new(child.take_stderr());
    let mut line = String::new();
    loop {
        line.clear();
        std::io::BufRead::read_line(&mut err, &mut line).unwrap();
        if line.contains("Waiting for") || line.is_empty() {
            break;
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    child.signal("TERM");
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut err, &mut rest).unwrap();
    let mut stdout = String::new();
    std::io::Read::read_to_string(&mut child.take_stdout(), &mut stdout).unwrap();
    (Some(child.wait_code()), stdout, rest)
}

#[tokio::test(flavor = "multi_thread")]
async fn run_stopped_while_waiting_leaves_the_vm_and_says_so() {
    let (code, stdout, rest) =
        tokio::task::block_in_place(|| run_stopped_while_waiting(&["run", "demo"]));
    assert_eq!(code, Some(143), "{rest}");
    assert!(rest.contains("m-1 is still starting"), "{rest}");
    assert_eq!(stdout.trim(), "m-1");
}

#[tokio::test(flavor = "multi_thread")]
async fn run_in_json_mode_names_the_vm_it_leaves_starting() {
    let (_, stdout, _) =
        tokio::task::block_in_place(|| run_stopped_while_waiting(&["--json", "run", "demo"]));
    let v: serde_json::Value = serde_json::from_str(stdout.lines().next().unwrap()).unwrap();
    assert_eq!(v["event"], "started");
    assert_eq!(v["microvmId"], "m-1");
}

#[tokio::test(flavor = "multi_thread")]
async fn run_takes_its_settings_from_a_plugin_context() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let dir = scratch("context");
    let ctx = dir.join("context.json");
    std::fs::write(
        &ctx,
        serde_json::json!({
            "schema": 1,
            "region": "us-west-2",
            "samconfig": {"idle_timeout": 120, "payload": "from-samconfig", "no_wait": true,
                          "unknown_key": 1},
            "microvm_images": [{
                "logical_id": "Demo", "physical_id": "demo",
                "egress_network_connectors": ["arn:from-template"],
                "hook_port": 8080,
            }],
        })
        .to_string(),
    )
    .unwrap();
    let ctx_arg = ctx.display().to_string();
    let out = lbx(&cp, &["--context", &ctx_arg, "run", "--max-duration", "99"])
        .run()
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stderr.contains("Image: Demo (demo)"), "{}", out.stderr);
    assert!(
        out.stderr.contains("declares hook port 8080"),
        "{}",
        out.stderr
    );
    let sent = run_request(&cp);
    assert_eq!(sent["idlePolicy"]["maxIdleDurationSeconds"], 120);
    assert_eq!(sent["runHookPayload"], "from-samconfig");
    assert_eq!(sent["maximumDurationInSeconds"], 99);
    assert_eq!(sent["egressNetworkConnectors"][0], "arn:from-template");

    std::fs::write(&ctx, "{\"schema\": 2}").unwrap();
    let out = lbx(&cp, &["--context", &ctx_arg, "list"]).run().await;
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("schema 1"), "{}", out.stderr);
    std::fs::write(
        &ctx,
        "{\"schema\": 1, \"samconfig\": {\"idle_timeout\": \"x\"}}",
    )
    .unwrap();
    let out = lbx(&cp, &["--context", &ctx_arg, "run", "demo"])
        .run()
        .await;
    assert!(
        out.stderr.contains("is not a whole number"),
        "{}",
        out.stderr
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_manifest_lists_the_commands_without_calling_aws() {
    let cp = Stub::start(|_| Resp::empty(500));
    let out = lbx(&cp, &["plugin-manifest"]).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.contains("port-forward"), "{}", out.stdout);
    assert!(cp.requests().is_empty());
}

// ------------------------------------------------------------------------------- exec

#[tokio::test(flavor = "multi_thread")]
async fn exec_streams_output_and_exits_with_the_commands_status() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let out = lbx(
        &cp,
        &[
            "exec",
            "m-1",
            "-e",
            "GREETING=hello",
            "--",
            "sh",
            "-c",
            "echo \"out $GREETING\"; echo err >&2; exit 3",
        ],
    )
    .run()
    .await;
    assert_eq!(out.code, 3, "{}", out.stderr);
    assert_eq!(out.stdout, "out hello\n");
    assert!(out.stderr.contains("err"), "{}", out.stderr);
    let dir = scratch("exec-cwd");
    let dir_arg = dir.display().to_string();
    let out = lbx(
        &cp,
        &[
            "exec",
            "m-1",
            "--cwd",
            &dir_arg,
            "--timeout",
            "30",
            "--",
            "pwd",
        ],
    )
    .run()
    .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(
        std::fs::canonicalize(out.stdout.trim()).unwrap(),
        std::fs::canonicalize(&dir).unwrap()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn exec_forwards_stdin_and_reports_a_timeout() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let out = lbx(&cp, &["exec", "-i", "m-1", "--", "cat"])
        .stdin(b"typed\n")
        .run()
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.stdout, "typed\n");
    let out = lbx(&cp, &["exec", "m-1", "--timeout", "1", "--", "sleep", "30"])
        .run()
        .await;
    assert_eq!(out.code, 124, "{}", out.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn exec_refuses_a_malformed_environment_pair() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let out = lbx(&cp, &["exec", "m-1", "-e", "NOEQUALS", "--", "true"])
        .run()
        .await;
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("is not KEY=VALUE"), "{}", out.stderr);
}

/// Start `lbx exec` of a shell script that prints `ready`, and wait for that line.
fn exec_until_ready(
    cp: &Stub,
    script: &str,
) -> (Spawned, std::io::BufReader<std::process::ChildStdout>) {
    let mut child = lbx(cp, &["exec", "m-1", "--", "sh", "-c", script]).spawn();
    let mut out = std::io::BufReader::new(child.take_stdout());
    let mut line = String::new();
    std::io::BufRead::read_line(&mut out, &mut line).unwrap();
    assert_eq!(line.trim(), "ready");
    std::thread::sleep(std::time::Duration::from_millis(200));
    (child, out)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_first_ctrl_c_goes_to_the_remote_command() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let (mut child, _out) =
        tokio::task::block_in_place(|| exec_until_ready(&cp, "echo ready; exec sleep 30"));
    child.signal("INT");
    assert_eq!(tokio::task::block_in_place(|| child.wait_code()), 130);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_ctrl_c_kills_the_remote_command() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let (mut child, _out) = tokio::task::block_in_place(|| {
        exec_until_ready(&cp, "trap '' INT; echo ready; exec sleep 30")
    });
    child.signal("INT");
    std::thread::sleep(std::time::Duration::from_millis(300));
    child.signal("INT");
    assert_eq!(tokio::task::block_in_place(|| child.wait_code()), 137);
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_stops_the_remote_command_and_exits_143() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let (mut child, _out) =
        tokio::task::block_in_place(|| exec_until_ready(&cp, "echo ready; exec sleep 30"));
    child.signal("TERM");
    assert_eq!(tokio::task::block_in_place(|| child.wait_code()), 143);
}
