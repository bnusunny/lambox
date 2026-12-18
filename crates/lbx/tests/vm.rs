//! The VM commands of the `lbx` binary: control plane against a local stand-in for AWS, and
//! daemon commands against a real `lambox-init` in this process.
#![cfg(target_os = "linux")]

mod support;

use support::*;

#[tokio::test(flavor = "multi_thread")]
async fn list_and_get_print_the_vms() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let out = lbx(&cp, &["list"]).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.starts_with("m-1  RUNNING"), "{}", out.stdout);
    assert!(out.stdout.contains("demo:1.0"), "{}", out.stdout);
    let out = lbx(&cp, &["get", "m-1"]).run().await;
    assert!(out.stdout.contains("role exec"), "{}", out.stdout);
    let out = lbx(&cp, &["--json", "get", "m-1"]).run().await;
    let v = &out.json_lines()[0];
    assert_eq!(v["microvmId"], "m-1");
    assert_eq!(v["endpoint"], vm.endpoint());
    assert_eq!(v["executionRoleArn"], "arn:aws:iam::123456789012:role/exec");
}

#[tokio::test(flavor = "multi_thread")]
async fn health_reports_the_daemon() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let out = lbx(&cp, &["health", "m-1"]).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.starts_with("lambox-init "), "{}", out.stdout);
    assert!(out.stdout.contains("protocol 1"), "{}", out.stdout);
    let out = lbx(&cp, &["health", "m-1", "--json"]).run().await;
    assert_eq!(out.json_lines()[0]["proto"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn suspend_resume_and_terminate_change_the_state() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    assert_eq!(lbx(&cp, &["suspend", "m-1", "--wait"]).run().await.code, 0);
    let out = lbx(&cp, &["list"]).run().await;
    assert!(out.stdout.contains("SUSPENDED"), "{}", out.stdout);
    assert_eq!(lbx(&cp, &["resume", "m-1", "--wait"]).run().await.code, 0);
    assert_eq!(lbx(&cp, &["suspend", "m-1"]).run().await.code, 0);
    assert_eq!(lbx(&cp, &["resume", "m-1"]).run().await.code, 0);
    assert_eq!(lbx(&cp, &["terminate", "m-1"]).run().await.code, 0);
    let out = lbx(&cp, &["list"]).run().await;
    assert!(out.stdout.contains("TERMINATED"), "{}", out.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_aws_error_is_reported_and_in_json_mode_is_an_object_on_stderr() {
    let cp = Stub::start(|_| Resp::error(403, "AccessDeniedException", "not allowed"));
    let out = lbx(&cp, &["get", "m-1"]).run().await;
    assert_eq!(out.code, 4);
    assert!(
        out.stderr
            .contains("lbx: AccessDeniedException: not allowed"),
        "{}",
        out.stderr
    );
    let out = lbx(&cp, &["get", "m-1"])
        .env("LAMBOX_OUTPUT_MODE", "json")
        .run()
        .await;
    assert_eq!(out.stdout, "", "stdout is for results only");
    let line: serde_json::Value = serde_json::from_str(out.stderr.trim()).unwrap();
    assert_eq!(line["event"], "error");
    assert_eq!(line["code"], "E_ACCESS_DENIED");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_without_a_home_has_no_home_in_get_and_refuses_flush() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let out = lbx(&cp, &["--json", "get", "m-1"]).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.json_lines()[0].get("home").is_none(), "{}", out.stdout);
    assert_eq!(out.stderr, "", "no home is not a warning");
    for verb in ["suspend", "terminate"] {
        let out = lbx(&cp, &[verb, "m-1", "--flush"]).run().await;
        assert_eq!(out.code, 6, "{verb}: {}", out.stderr);
    }
    let out = lbx(&cp, &["list"]).run().await;
    assert!(
        out.stdout.contains("RUNNING"),
        "a failed flush keeps the VM: {}",
        out.stdout
    );
    assert!(vm.requests("/v1/home/flush").len() == 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn run_home_with_a_bad_spec_fails_and_names_the_running_vm() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let out = lbx(
        &cp,
        &[
            "run",
            "--home",
            "crew",
            "--home-fs",
            "bad",
            "--home-path",
            "/srv/home",
        ],
    )
    .run()
    .await;
    assert_eq!(out.code, 1, "{}", out.stderr);
    assert_eq!(out.stdout, "m-1\n", "the id is on stdout for a script");
    assert!(out.stderr.contains("m-1 is running"), "{}", out.stderr);
    assert!(
        out.stderr.contains("E_BAD_REQUEST") || out.stderr.contains("fs must"),
        "{}",
        out.stderr
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn run_home_sends_only_the_typed_settings_and_get_and_flush_report_the_home() {
    let vm = fake_vm::start_home().await;
    let cp = control_plane(vm.endpoint());
    let out = lbx(
        &cp,
        &[
            "--json",
            "run",
            "--home",
            "crew",
            "--home-fs",
            "fs-1",
            "--home-path",
            "/srv/home",
            "--home-mode",
            "tar",
            "--home-keep",
            "5",
        ],
    )
    .run()
    .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let lines = out.json_lines();
    assert_eq!(
        lines[0]["event"], "started",
        "the id comes before the setup"
    );
    assert_eq!(lines[0]["microvmId"], "m-1");
    let v = lines.last().unwrap();
    assert_eq!(
        (v["event"].as_str(), v["home"]["home_id"].as_str()),
        (Some("ready"), Some("crew"))
    );
    let sent = vm.homes();
    assert_eq!(
        sent[0],
        serde_json::json!({"fs": "fs-1", "home_id": "crew", "path": "/srv/home",
                           "mode": "tar", "keep_generations": 5}),
        "defaults must stay unset"
    );
    let sent_run = cp
        .requests()
        .into_iter()
        .find(|r| r.method == "POST" && r.path == format!("{API}/microvms"))
        .unwrap()
        .json();
    assert_eq!(
        sent_run["imageIdentifier"],
        image_arn("lambox-home"),
        "the home image is the default"
    );
    assert!(out.stderr.contains("starts lambox-home"), "{}", out.stderr);

    let out = lbx(
        &cp,
        &[
            "run",
            "demo",
            "--home",
            "crew",
            "--home-fs",
            "fs-1",
            "--home-path",
            "/srv/home",
        ],
    )
    .run()
    .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let runs: Vec<_> = cp
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST" && r.path == format!("{API}/microvms"))
        .collect();
    assert_eq!(
        runs[1].json()["imageIdentifier"],
        image_arn("demo"),
        "an image wins"
    );
    let out = lbx(&cp, &["--json", "get", "m-1"]).run().await;
    assert_eq!(out.json_lines()[0]["home"]["path"], "/srv/home");
    let out = lbx(&cp, &["get", "m-1"]).run().await;
    assert!(
        out.stdout.contains("\n  home crew fs-1 at /srv/home: tar"),
        "{}",
        out.stdout
    );

    let out = lbx(&cp, &["--json", "suspend", "m-1", "--flush"])
        .run()
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let v = &out.json_lines()[0];
    assert_eq!(
        (v["event"].as_str(), v["flush"]["generation"].as_str()),
        (Some("suspend"), Some("1797500000000"))
    );
    let out = lbx(&cp, &["terminate", "m-1", "--flush"]).run().await;
    assert!(
        out.stdout.contains("generation 1797500000000: 2048 bytes"),
        "{}",
        out.stdout
    );
    let out = lbx(&cp, &["list"]).run().await;
    assert!(out.stdout.contains("TERMINATED"), "{}", out.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn run_home_without_the_home_image_says_how_to_build_it() {
    let cp = Stub::start(|_| Resp::ok(serde_json::json!({"items": []})));
    let out = lbx(
        &cp,
        &[
            "run",
            "--home",
            "crew",
            "--home-fs",
            "fs-1",
            "--home-path",
            "/h",
        ],
    )
    .run()
    .await;
    assert_eq!(out.code, 6, "{}", out.stderr);
    assert!(
        out.stderr.contains(
            "lbx image ensure image/home --name lambox-home --privileged \
             --build-role <BUILD_ROLE_ARN> --bucket <BUCKET>"
        ),
        "{}",
        out.stderr
    );
    let out = lbx(
        &cp,
        &[
            "run",
            "nope",
            "--home",
            "c",
            "--home-fs",
            "f",
            "--home-path",
            "/h",
        ],
    )
    .run()
    .await;
    assert!(
        !out.stderr.contains("image ensure"),
        "only for the default: {}",
        out.stderr
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_does_not_wait_for_a_daemon_that_does_not_answer() {
    let vm = fake_vm::start_home().await;
    vm.stall_home
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let cp = control_plane(vm.endpoint());
    let started = std::time::Instant::now();
    let out = lbx(&cp, &["get", "m-1"]).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.starts_with("m-1"), "{}", out.stdout);
    assert!(
        out.stderr.contains("could not read the home of m-1"),
        "{}",
        out.stderr
    );
    assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signal_during_the_home_setup_ends_run_and_the_id_is_on_stdout() {
    let vm = fake_vm::start_home().await;
    vm.stall_home
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let cp = control_plane(vm.endpoint());
    let mut child = lbx(
        &cp,
        &[
            "run",
            "--home",
            "crew",
            "--home-fs",
            "fs-1",
            "--home-path",
            "/h",
        ],
    )
    .spawn();
    for _ in 0..200 {
        if !vm.requests("/v1/home").is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        !vm.requests("/v1/home").is_empty(),
        "the setup never started"
    );
    child.signal("TERM");
    let mut stdout = child.take_stdout();
    let (code, text) = tokio::task::spawn_blocking(move || {
        let code = child.wait_code();
        let mut text = String::new();
        std::io::Read::read_to_string(&mut stdout, &mut text).unwrap();
        (code, text)
    })
    .await
    .unwrap();
    assert_eq!((code, text.as_str()), (143, "m-1\n"));
}
