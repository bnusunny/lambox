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
async fn a_vm_without_a_home_reports_not_found_and_a_bad_spec_is_refused() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let out = lbx(&cp, &["home", "status", "m-1"]).run().await;
    assert_eq!(out.code, 6, "{}", out.stderr);
    let out = lbx(&cp, &["home", "flush", "m-1", "--json"]).run().await;
    assert_eq!(out.code, 6, "{}", out.stderr);
    let out = lbx(
        &cp,
        &[
            "home",
            "up",
            "m-1",
            "--fs",
            "bad",
            "--home-id",
            "crew",
            "--path",
            "/srv/home",
        ],
    )
    .run()
    .await;
    assert_eq!(out.code, 1, "{}", out.stderr);
    assert!(
        out.stderr.contains("E_BAD_REQUEST") || out.stderr.contains("fs must"),
        "{}",
        out.stderr
    );
}
