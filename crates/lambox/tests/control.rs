//! The control plane against a local stand-in for the Lambda MicroVMs API.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use lambox::{Error, Microvms, RunOptions};
use serde_json::json;
use support::*;

const API: &str = "/2025-09-09";

/// A stub that answers `GET /microvm-images` with one page per call.
fn paged_images(pages: Vec<serde_json::Value>) -> Stub {
    let n = Arc::new(AtomicUsize::new(0));
    Stub::start(move |req| {
        if req.path == format!("{API}/microvm-images") {
            let i = n.fetch_add(1, Ordering::SeqCst);
            return Resp::ok(pages[i.min(pages.len() - 1)].clone());
        }
        Resp::error(404, "ResourceNotFoundException", "no such route")
    })
}

#[tokio::test]
async fn an_arn_is_not_looked_up_and_a_name_is_found_across_pages() {
    let stub = paged_images(vec![
        json!({"items": [image("other", "CREATED"), image("demo", "DELETED")], "nextToken": "p2"}),
        json!({"items": [image("demo", "CREATED")]}),
    ]);
    let vms = microvms(&stub);
    assert_eq!(vms.region(), "us-west-2");
    assert!(vms.config().region().is_some());
    let _ = vms.client();
    let arn = "arn:aws:lambda:us-west-2:1:microvm-image:x";
    assert_eq!(vms.image_arn(arn).await.unwrap(), arn);
    assert!(stub.requests().is_empty());
    // The DELETED image of that name is skipped; the live one on page 2 is found.
    assert_eq!(vms.image_arn("demo").await.unwrap(), image_arn("demo"));
    assert_eq!(stub.requests().len(), 2);
    assert_eq!(stub.requests()[1].query, "nextToken=p2");
}

#[tokio::test]
async fn an_unknown_image_name_is_an_error_naming_the_region() {
    let stub = paged_images(vec![json!({"items": [image("other", "CREATED")]})]);
    let e = microvms(&stub).image_arn("demo").await.unwrap_err();
    assert!(matches!(e, Error::Invalid(_)), "{e}");
    assert_eq!(
        e.to_string(),
        "no MicroVM image named \"demo\" in us-west-2"
    );
}

#[tokio::test]
async fn a_service_error_keeps_its_code_and_message() {
    let stub = Stub::start(|_| Resp::error(403, "AccessDeniedException", "not allowed"));
    let e = microvms(&stub).get("m-1").await.unwrap_err();
    assert!(matches!(e, Error::Aws(_)), "{e}");
    assert_eq!(e.to_string(), "AccessDeniedException: not allowed");
    assert!(!e.retryable() && e.code().is_none());
}

#[tokio::test]
async fn run_sends_every_option_and_returns_the_vm() {
    let stub = Stub::start(|req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", p) if p == format!("{API}/microvm-images/{}/versions", image_arn("demo")) => {
            Resp::ok(json!({"items": [{
                "imageArn": image_arn("demo"), "imageVersion": "2.0", "state": "SUCCESSFUL",
                "status": "ACTIVE", "createdAt": 1_700_000_000,
            }]}))
        }
        ("GET", p) if p == format!("{API}/microvm-images") => {
            Resp::ok(json!({"items": [image("demo", "CREATED")]}))
        }
        ("POST", p) if p == format!("{API}/microvms") => {
            Resp::ok(vm("m-1", "PENDING", "m-1.example"))
        }
        _ => Resp::error(404, "ResourceNotFoundException", &req.path),
    });
    let vms = microvms(&stub);
    let options = RunOptions {
        app_payload: Some("{\"a\":1}".into()),
        egress_connectors: vec!["arn:aws:lambda:us-west-2:1:network-connector:nc".into()],
        execution_role: Some("arn:aws:iam::1:role/r".into()),
        image_version: Some("2".into()),
        max_idle_seconds: 60,
        suspended_seconds: 120,
        auto_resume: false,
        max_duration_seconds: 900,
        ..RunOptions::new("demo")
    };
    let started = vms.run(&options).await.unwrap();
    assert_eq!(started.microvm_id, "m-1");
    assert_eq!(started.endpoint, "m-1.example");
    assert_eq!(started.image_arn, image_arn("demo"));
    let sent = stub
        .requests()
        .into_iter()
        .find(|r| r.method == "POST")
        .unwrap()
        .json();
    assert_eq!(sent["imageIdentifier"], image_arn("demo"));
    assert_eq!(sent["imageVersion"], "2.0");
    assert_eq!(sent["runHookPayload"], "{\"a\":1}");
    assert_eq!(sent["executionRoleArn"], "arn:aws:iam::1:role/r");
    assert_eq!(sent["maximumDurationInSeconds"], 900);
    assert_eq!(sent["idlePolicy"]["maxIdleDurationSeconds"], 60);
    assert_eq!(sent["idlePolicy"]["suspendedDurationSeconds"], 120);
    assert_eq!(sent["idlePolicy"]["autoResumeEnabled"], false);
    assert_eq!(sent["egressNetworkConnectors"].as_array().unwrap().len(), 1);
    assert_eq!(
        sent["ingressNetworkConnectors"][0],
        "arn:aws:lambda:us-west-2:aws:network-connector:aws-network-connector:HTTP_INGRESS"
    );
}

#[tokio::test]
async fn run_refuses_an_oversized_payload_before_calling_aws() {
    let stub = Stub::start(|_| Resp::empty(500));
    let options = RunOptions {
        app_payload: Some("x".repeat(lambox::control::RUN_HOOK_PAYLOAD_MAX + 1)),
        ..RunOptions::new("arn:aws:lambda:us-west-2:1:microvm-image:x")
    };
    let e = microvms(&stub).run(&options).await.unwrap_err();
    assert!(e.to_string().contains("the platform accepts 4096"), "{e}");
    assert!(stub.requests().is_empty());
}

#[tokio::test]
async fn run_refuses_a_version_that_is_not_active() {
    let stub = Stub::start(|req| {
        if req.path.ends_with("/versions") {
            Resp::ok(json!({"items": [{
                "imageArn": image_arn("demo"), "imageVersion": "1.0", "state": "SUCCESSFUL",
                "status": "INACTIVE", "createdAt": 1_700_000_000,
            }]}))
        } else {
            Resp::error(500, "InternalFailure", "should not run")
        }
    });
    let options = RunOptions {
        image_version: Some("1".into()),
        ..RunOptions::new(image_arn("demo"))
    };
    let e = microvms(&stub).run(&options).await.unwrap_err();
    assert!(e.to_string().contains("retired"), "{e}");
}

#[tokio::test]
async fn get_and_list_report_what_the_service_says() {
    let stub = Stub::start(|req| match req.path.as_str() {
        p if p == format!("{API}/microvms/m-1") => Resp::ok(vm("m-1", "RUNNING", "m-1.example")),
        p if p == format!("{API}/microvms/m-2") => {
            let mut v = vm("m-2", "TERMINATED", "");
            v["stateReason"] = json!("idle");
            Resp::ok(v)
        }
        p if p == format!("{API}/microvms") && req.query.is_empty() => Resp::ok(json!({
            "items": [{"microvmId": "m-1", "state": "RUNNING", "imageArn": image_arn("demo"),
                       "imageVersion": "1.0", "startedAt": 1_700_000_000}],
            "nextToken": "t2",
        })),
        p if p == format!("{API}/microvms") => Resp::ok(json!({
            "items": [{"microvmId": "m-2", "state": "TERMINATED", "imageArn": image_arn("demo"),
                       "imageVersion": "2.0", "startedAt": 1_700_000_100}],
        })),
        _ => Resp::error(404, "ResourceNotFoundException", "no"),
    });
    let vms = microvms(&stub);
    let one = vms.get("m-1").await.unwrap();
    assert_eq!(one.state, "RUNNING");
    assert_eq!(one.endpoint.as_deref(), Some("m-1.example"));
    assert_eq!(
        one.execution_role_arn.as_deref(),
        Some("arn:aws:iam::123456789012:role/exec")
    );
    let two = vms.get("m-2").await.unwrap();
    assert_eq!(
        (two.endpoint, two.state_reason.as_deref()),
        (None, Some("idle"))
    );
    let all = vms.list().await.unwrap();
    assert_eq!(
        all.iter()
            .map(|i| i.microvm_id.as_str())
            .collect::<Vec<_>>(),
        ["m-1", "m-2"]
    );
    assert!(
        all.iter()
            .all(|i| i.endpoint.is_none() && i.execution_role_arn.is_none())
    );
}

#[tokio::test]
async fn suspend_resume_and_terminate_call_their_operations() {
    let stub = Stub::start(|req| {
        if req.method == "POST" || req.method == "DELETE" {
            Resp::json(
                200,
                json!({"microvmId": "m-1", "state": "SUSPENDING", "startedAt": 1_700_000_000,
                       "imageArn": image_arn("demo"), "imageVersion": "1.0", "endpoint": "e"}),
            )
        } else {
            Resp::error(404, "ResourceNotFoundException", "no")
        }
    });
    let vms = microvms(&stub);
    vms.suspend("m-1").await.unwrap();
    vms.resume("m-1").await.unwrap();
    vms.terminate("m-1").await.unwrap();
    let seen: Vec<_> = stub
        .requests()
        .into_iter()
        .map(|r| format!("{} {}", r.method, r.path))
        .collect();
    assert_eq!(
        seen,
        [
            format!("POST {API}/microvms/m-1/suspend"),
            format!("POST {API}/microvms/m-1/resume"),
            format!("DELETE {API}/microvms/m-1"),
        ]
    );
}

/// A stub whose `GetMicrovm` walks through `states`, staying on the last.
fn walking(states: Vec<(&'static str, Option<&'static str>)>) -> Stub {
    let n = Arc::new(AtomicUsize::new(0));
    Stub::start(move |_| {
        let (state, reason) = states[n.fetch_add(1, Ordering::SeqCst).min(states.len() - 1)];
        let mut v = vm("m-1", state, "m-1.example");
        v["stateReason"] = json!(reason);
        Resp::ok(v)
    })
}

#[tokio::test]
async fn wait_returns_when_the_vm_is_in_a_wanted_state() {
    let stub = walking(vec![("RUNNING", None)]);
    let info = microvms(&stub)
        .wait("m-1", &["RUNNING", "SUSPENDED"], Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(info.state, "RUNNING");
}

#[tokio::test]
async fn wait_polls_until_the_state_changes() {
    let stub = walking(vec![("PENDING", None), ("RUNNING", None)]);
    let info = microvms(&stub)
        .wait("m-1", &["RUNNING"], Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(info.state, "RUNNING");
    assert_eq!(stub.requests().len(), 2);
}

#[tokio::test]
async fn wait_fails_on_a_terminated_vm_with_its_reason() {
    let stub = walking(vec![("TERMINATED", Some("max duration"))]);
    let e = microvms(&stub)
        .wait("m-1", &["RUNNING"], Duration::from_secs(5))
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), "m-1 terminated: max duration");
    let stub = walking(vec![("TERMINATED", None)]);
    let e = microvms(&stub)
        .wait("m-1", &["RUNNING"], Duration::from_secs(5))
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), "m-1 terminated: no reason given");
}

#[tokio::test]
async fn wait_gives_up_after_the_timeout() {
    let stub = walking(vec![("PENDING", None)]);
    let e = microvms(&stub)
        .wait("m-1", &["RUNNING"], Duration::ZERO)
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), "m-1 is still PENDING after 0s");
}

#[tokio::test]
async fn a_vm_without_an_endpoint_has_no_daemon() {
    let stub = Stub::start(|_| Resp::ok(vm("m-1", "PENDING", "")));
    let e = microvms(&stub).daemon("m-1").await.err().unwrap();
    assert_eq!(e.to_string(), "m-1 has no endpoint (state PENDING)");
}

#[test]
fn a_config_without_a_region_is_refused() {
    let config = aws_config::SdkConfig::builder().build();
    let e = Microvms::from_config(config).err().unwrap();
    assert!(e.to_string().contains("no AWS region"), "{e}");
}
