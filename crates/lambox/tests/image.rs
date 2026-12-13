//! Image calls against local stand-ins for the MicroVMs API, S3 and CloudWatch Logs.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use lambox::image::ImageSpec;
use lambox::package::Arch;
use serde_json::{Value, json};
use support::*;

const API: &str = "/2025-09-09";
const ROLE: &str = "arn:aws:iam::123456789012:role/build";

fn versions_path(name: &str) -> String {
    format!("{API}/microvm-images/{}/versions", image_arn(name))
}

fn version(v: &str, state: &str, status: &str) -> Value {
    json!({"imageArn": image_arn("demo"), "imageVersion": v, "state": state,
           "status": status, "createdAt": 1_700_000_000, "stateReason": null})
}

fn build(v: &str, id: &str, state: &str) -> Value {
    json!({"imageArn": image_arn("demo"), "imageVersion": v, "buildId": id, "buildState": state,
           "architecture": "ARM64", "chipset": "GRAVITON", "chipsetGeneration": "3",
           "stateReason": if state == "FAILED" { json!("boom") } else { Value::Null },
           "createdAt": 1_700_000_000})
}

fn spec() -> ImageSpec {
    ImageSpec::lambox("demo", "s3://bucket/ctx.zip", ROLE, "us-west-2")
}

// --------------------------------------------------------------------------------- S3

#[tokio::test]
async fn upload_context_puts_the_zip_unless_it_is_already_there() {
    let have = Arc::new(Mutex::new(false));
    let h = have.clone();
    let stub = Stub::start(move |req| match req.method.as_str() {
        "HEAD" if *h.lock().unwrap() => Resp::empty(200),
        "HEAD" => Resp::empty(404),
        "PUT" => {
            *h.lock().unwrap() = true;
            Resp {
                headers: vec![("etag".into(), "\"abc\"".into())],
                ..Resp::empty(200)
            }
        }
        _ => Resp::empty(400),
    });
    let vms = microvms(&stub);
    assert!(
        vms.upload_context("bucket", "p/demo/x.zip", b"PK-zip".to_vec())
            .await
            .unwrap()
    );
    assert!(
        !vms.upload_context("bucket", "p/demo/x.zip", b"PK-zip".to_vec())
            .await
            .unwrap()
    );
    let put = stub
        .requests()
        .into_iter()
        .find(|r| r.method == "PUT")
        .unwrap();
    assert_eq!(put.path, "/bucket/p/demo/x.zip");
    assert_eq!(put.header("content-type"), Some("application/zip"));
    assert!(!put.body.is_empty());
}

#[tokio::test]
async fn upload_context_reports_other_failures() {
    let stub = Stub::start(|req| match req.method.as_str() {
        "HEAD" => Resp::empty(403),
        _ => Resp::empty(500),
    });
    let e = microvms(&stub)
        .upload_context("bucket", "k", b"zip".to_vec())
        .await
        .unwrap_err();
    assert!(matches!(e, lambox::Error::Aws(_)), "{e}");
    let stub = Stub::start(|req| match req.method.as_str() {
        "HEAD" => Resp::empty(404),
        _ => Resp {
            status: 403,
            headers: vec![("content-type".into(), "application/xml".into())],
            body: b"<Error><Code>AccessDenied</Code><Message>denied</Message></Error>".to_vec(),
        },
    });
    let e = microvms(&stub)
        .upload_context("bucket", "k", b"zip".to_vec())
        .await
        .unwrap_err();
    assert!(e.to_string().contains("denied"), "{e}");
}

// ------------------------------------------------------------------------ list and get

fn images_stub() -> Stub {
    Stub::start(|req| match req.path.as_str() {
        p if p == format!("{API}/microvm-images") && req.query.is_empty() => Resp::ok(
            json!({"items": [image("a", "CREATED"), image("gone", "DELETED")], "nextToken": "n"}),
        ),
        p if p == format!("{API}/microvm-images") => {
            Resp::ok(json!({"items": [image("demo", "UPDATING")]}))
        }
        p if p == format!("{API}/managed-microvm-images") && req.query.is_empty() => Resp::ok(
            json!({"items": [{"imageArn": "arn:m:1", "createdAt": 1, "updatedAt": 2}], "nextToken": "n"}),
        ),
        p if p == format!("{API}/managed-microvm-images") => {
            Resp::ok(json!({"items": [{"imageArn": "arn:m:2", "createdAt": 1, "updatedAt": 2}]}))
        }
        p if p == format!("{API}/microvm-images/{}", image_arn("demo")) => {
            let mut i = image("demo", "UPDATING");
            i["updatedAt"] = json!(1_700_000_500);
            i["latestFailedImageVersion"] = json!("2.0");
            Resp::ok(i)
        }
        _ => Resp::error(404, "ResourceNotFoundException", &req.path),
    })
}

#[tokio::test]
async fn images_are_listed_across_pages_and_found_by_name() {
    let stub = images_stub();
    let vms = microvms(&stub);
    let all = vms.list_images().await.unwrap();
    assert_eq!(
        all.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
        ["a", "gone", "demo"]
    );
    assert_eq!(all[0].latest_active_version.as_deref(), Some("1.0"));
    assert!(all[0].updated_at.is_none());
    assert!(vms.find_image("gone").await.unwrap().is_none());
    assert!(vms.find_image("nope").await.unwrap().is_none());
    assert_eq!(
        vms.find_image("demo").await.unwrap().unwrap().state,
        "UPDATING"
    );
    assert_eq!(
        vms.list_managed_images().await.unwrap(),
        ["arn:m:1", "arn:m:2"]
    );
}

#[tokio::test]
async fn get_image_reads_one_image() {
    let stub = images_stub();
    let i = microvms(&stub).get_image(&image_arn("demo")).await.unwrap();
    assert_eq!(i.name, "demo");
    assert_eq!(i.latest_failed_version.as_deref(), Some("2.0"));
    assert!(i.updated_at.unwrap().starts_with("2023-11-14T"));
    assert!(i.created_at.starts_with("2023-11-14T"));
}

// ------------------------------------------------------------------------------ build

/// A service with the images in `existing` (name, state), recording what is created or
/// updated.
fn building(existing: Vec<(&'static str, &'static str)>) -> Stub {
    Stub::start(move |req| {
        let list = format!("{API}/microvm-images");
        let created = |state: &str| {
            let mut i = image("demo", state);
            i["baseImageArn"] = json!("arn:base");
            i
        };
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", p) if p == list => Resp::ok(json!({
                "items": existing.iter().map(|(n, s)| image(n, s)).collect::<Vec<_>>()
            })),
            ("POST", p) if p == list => Resp::json(201, created("CREATING")),
            ("PUT", _) => Resp::ok(created("UPDATING")),
            ("GET", p) if p.starts_with(&list) => Resp::ok(image("demo", "CREATING")),
            _ => Resp::error(404, "ResourceNotFoundException", &req.path),
        }
    })
}

#[tokio::test]
async fn build_creates_a_new_image_with_the_whole_spec() {
    let stub = building(vec![]);
    let mut s = spec();
    s.base_image_version = Some("3".into());
    s.memory_mib = 2048;
    s.privileged = true;
    s.environment.insert("K".into(), "V".into());
    s.egress_connectors = vec!["arn:nc".into()];
    s.description = Some("a demo".into());
    s.tags.insert("team".into(), "x".into());
    s.kms_key = Some("arn:kms".into());
    let started = microvms(&stub).build_image(&s).await.unwrap();
    assert!(started.created);
    assert_eq!(started.image.state, "CREATING");
    let sent = stub
        .requests()
        .into_iter()
        .find(|r| r.method == "POST")
        .unwrap()
        .json();
    assert_eq!(sent["name"], "demo");
    assert_eq!(sent["baseImageVersion"], "3");
    assert_eq!(sent["buildRoleArn"], ROLE);
    assert_eq!(sent["codeArtifact"]["uri"], "s3://bucket/ctx.zip");
    assert_eq!(sent["resources"][0]["minimumMemoryInMiB"], 2048);
    assert_eq!(sent["cpuConfigurations"][0]["architecture"], "ARM_64");
    assert_eq!(sent["cpuConfigurations"].as_array().unwrap().len(), 1);
    assert_eq!(sent["additionalOsCapabilities"][0], "ALL");
    assert_eq!(sent["environmentVariables"]["K"], "V");
    assert_eq!(sent["tags"]["team"], "x");
    assert_eq!(sent["kmsKeyIdentifier"], "arn:kms");
    assert_eq!(sent["description"], "a demo");
    assert_eq!(sent["egressNetworkConnectors"][0], "arn:nc");
    assert_eq!(sent["hooks"]["port"], 9100);
    assert!(sent["clientToken"].is_string());
}

#[tokio::test]
async fn build_makes_a_new_version_of_an_existing_image() {
    let stub = building(vec![("demo", "CREATED")]);
    let started = microvms(&stub).build_image(&spec()).await.unwrap();
    assert!(!started.created);
    let put = stub
        .requests()
        .into_iter()
        .find(|r| r.method == "PUT")
        .unwrap();
    assert_eq!(
        put.path,
        format!("{API}/microvm-images/{}", image_arn("demo"))
    );
    assert!(put.json().get("additionalOsCapabilities").is_none());
    assert!(put.json().get("tags").is_none());
}

#[tokio::test]
async fn an_x86_64_spec_asks_for_x86_64_on_create_and_on_a_new_version() {
    for existing in [vec![], vec![("demo", "CREATED")]] {
        let create = existing.is_empty();
        let stub = building(existing);
        let mut s = spec();
        s.arch = Arch::X86_64;
        microvms(&stub).build_image(&s).await.unwrap();
        let sent = stub
            .requests()
            .into_iter()
            .find(|r| r.method == if create { "POST" } else { "PUT" })
            .unwrap()
            .json();
        assert_eq!(sent["cpuConfigurations"][0]["architecture"], "X86_64");
        assert_eq!(sent["cpuConfigurations"].as_array().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn build_refuses_an_image_that_is_not_settled() {
    let stub = building(vec![("demo", "DELETING")]);
    let e = microvms(&stub).build_image(&spec()).await.unwrap_err();
    assert_eq!(
        e.to_string(),
        "demo is being deleted; build again once it is gone"
    );
    let stub = building(vec![("demo", "UPDATING")]);
    let e = microvms(&stub).build_image(&spec()).await.unwrap_err();
    assert_eq!(
        e.to_string(),
        "demo is UPDATING; wait for it to finish first"
    );
}

#[tokio::test]
async fn a_deleted_image_of_the_same_name_is_built_again_as_new() {
    let stub = building(vec![("demo", "DELETED")]);
    assert!(microvms(&stub).build_image(&spec()).await.unwrap().created);
}

// -------------------------------------------------------------------- versions, builds

fn versioned() -> Stub {
    Stub::start(move |req| {
        let list = format!("{API}/microvm-images");
        let vp = versions_path("demo");
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", p) if p == list => Resp::ok(json!({"items": [image("demo", "CREATED")]})),
            ("GET", p) if p == vp && req.query.is_empty() => Resp::ok(json!({
                "items": [version("10.0", "SUCCESSFUL", "ACTIVE"), version("2.0", "FAILED", "INACTIVE")],
                "nextToken": "n"
            })),
            ("GET", p) if p == vp => {
                Resp::ok(json!({"items": [version("1.0", "SUCCESSFUL", "ACTIVE")]}))
            }
            ("GET", p) if p == format!("{vp}/2.0/builds") => Resp::ok(json!({"items": [
                build("2.0", "b1", "FAILED"), build("2.0", "b2", "SUCCEEDED")
            ]})),
            ("PATCH", p) if p.starts_with(&vp) => {
                Resp::ok(version("1.0", "SUCCESSFUL", "INACTIVE"))
            }
            ("DELETE", _) => Resp::json(202, json!({})),
            _ => Resp::error(404, "ResourceNotFoundException", &req.path),
        }
    })
}

#[tokio::test]
async fn versions_come_back_in_numeric_order() {
    let stub = versioned();
    let vs = microvms(&stub).list_image_versions("demo").await.unwrap();
    assert_eq!(
        vs.iter().map(|v| v.version.as_str()).collect::<Vec<_>>(),
        ["1.0", "2.0", "10.0"]
    );
    assert_eq!(vs[1].status, "INACTIVE");
}

#[tokio::test]
async fn builds_of_a_version_are_listed_with_their_chipset() {
    let stub = versioned();
    let bs = microvms(&stub)
        .list_image_builds("demo", Some("2.0"))
        .await
        .unwrap();
    assert_eq!(bs.len(), 2);
    assert_eq!(bs[0].chipset, "graviton3");
    assert_eq!(bs[0].reason.as_deref(), Some("boom"));
    assert_eq!(bs[1].state, "SUCCEEDED");
    assert_eq!(bs[1].architecture, "ARM64");
}

#[tokio::test]
async fn a_version_is_resolved_before_it_is_changed() {
    let stub = versioned();
    let vms = microvms(&stub);
    assert_eq!(vms.resolve_image_version("demo", "2").await.unwrap(), "2.0");
    let e = vms.resolve_image_version("demo", "7").await.unwrap_err();
    assert_eq!(
        e.to_string(),
        "demo has no version \"7\"; it has 1.0, 2.0, 10.0"
    );
    vms.set_image_version_active("demo", "1", false)
        .await
        .unwrap();
    vms.set_image_version_active("demo", "1", true)
        .await
        .unwrap();
    let patches: Vec<_> = stub
        .requests()
        .into_iter()
        .filter(|r| r.method == "PATCH")
        .collect();
    assert_eq!(patches.len(), 2);
    assert!(patches[0].path.ends_with("/versions/1.0"));
    assert_eq!(patches[0].json()["status"], "INACTIVE");
    assert_eq!(patches[1].json()["status"], "ACTIVE");
}

#[tokio::test]
async fn images_and_versions_are_deleted_by_resolved_name() {
    let stub = versioned();
    let vms = microvms(&stub);
    vms.delete_image_version("demo", "2").await.unwrap();
    vms.delete_image("demo").await.unwrap();
    let deletes: Vec<_> = stub
        .requests()
        .into_iter()
        .filter(|r| r.method == "DELETE")
        .map(|r| r.path)
        .collect();
    assert_eq!(
        deletes,
        [
            format!("{}/2.0", versions_path("demo")),
            format!("{API}/microvm-images/{}", image_arn("demo")),
        ]
    );
}

// ---------------------------------------------------------------------------- waiting

/// An image that is `states[n]` on the n-th read, with a build of its latest version.
fn settling(states: Vec<&'static str>) -> Stub {
    let n = Arc::new(AtomicUsize::new(0));
    Stub::start(move |req| {
        let vp = versions_path("demo");
        match req.path.as_str() {
            p if p == format!("{API}/microvm-images/{}", image_arn("demo")) => {
                let i = n.fetch_add(1, Ordering::SeqCst).min(states.len() - 1);
                Resp::ok(image("demo", states[i]))
            }
            p if p == vp => Resp::ok(json!({"items": [version("1.0", "SUCCESSFUL", "ACTIVE")]})),
            p if p == format!("{vp}/1.0/builds") => {
                Resp::ok(json!({"items": [build("1.0", "b", "SUCCEEDED")]}))
            }
            _ => Resp::error(404, "ResourceNotFoundException", &req.path),
        }
    })
}

#[tokio::test]
async fn wait_image_reports_each_change_until_the_state_settles() {
    let stub = settling(vec!["CREATING", "CREATING", "CREATED"]);
    let mut reports = Vec::new();
    let done = microvms(&stub)
        .wait_image(
            &image_arn("demo"),
            Duration::from_millis(10),
            Duration::from_secs(30),
            |info, builds| reports.push((info.state.clone(), builds.len())),
        )
        .await
        .unwrap();
    assert_eq!(done.state, "CREATED");
    // The repeated CREATING is not reported twice.
    assert_eq!(
        reports,
        [("CREATING".to_string(), 1), ("CREATED".to_string(), 1)]
    );
}

#[tokio::test]
async fn wait_image_rereads_a_failed_image_until_its_builds_say_why() {
    // The platform sets CREATE_FAILED before it writes the builds' reasons.
    let reads = Arc::new(AtomicUsize::new(0));
    let r = reads.clone();
    let stub = Stub::start(move |req| {
        let vp = versions_path("demo");
        match req.path.as_str() {
            p if p == format!("{API}/microvm-images/{}", image_arn("demo")) => {
                Resp::ok(image("demo", "CREATE_FAILED"))
            }
            p if p == vp => Resp::ok(json!({"items": [version("1.0", "FAILED", "INACTIVE")]})),
            p if p == format!("{vp}/1.0/builds") => {
                let mut b = build("1.0", "b", "FAILED");
                if r.fetch_add(1, Ordering::SeqCst) < 2 {
                    b["stateReason"] = Value::Null;
                }
                Resp::ok(json!({"items": [b]}))
            }
            _ => Resp::error(404, "ResourceNotFoundException", &req.path),
        }
    });
    let mut last = Vec::new();
    let done = microvms(&stub)
        .wait_image(
            &image_arn("demo"),
            Duration::from_millis(10),
            Duration::from_secs(30),
            |_, b| last = b.iter().map(|b| b.reason.clone()).collect(),
        )
        .await
        .unwrap();
    assert_eq!(done.state, "CREATE_FAILED");
    assert_eq!(last, [Some("boom".to_string())]);
}

#[tokio::test]
async fn wait_image_stops_rereading_a_failed_image_whose_builds_never_say_why() {
    let stub = Stub::start(move |req| {
        let vp = versions_path("demo");
        match req.path.as_str() {
            p if p == format!("{API}/microvm-images/{}", image_arn("demo")) => {
                Resp::ok(image("demo", "CREATE_FAILED"))
            }
            p if p == vp => Resp::ok(json!({"items": [version("1.0", "FAILED", "INACTIVE")]})),
            p if p == format!("{vp}/1.0/builds") => {
                let mut b = build("1.0", "b", "FAILED");
                b["stateReason"] = Value::Null;
                Resp::ok(json!({"items": [b]}))
            }
            _ => Resp::error(404, "ResourceNotFoundException", &req.path),
        }
    });
    let done = microvms(&stub)
        .wait_image(
            &image_arn("demo"),
            Duration::from_millis(10),
            Duration::from_secs(30),
            |_, _| {},
        )
        .await
        .unwrap();
    assert_eq!(done.state, "CREATE_FAILED");
}

#[tokio::test]
async fn wait_image_gives_up_after_the_timeout() {
    let stub = settling(vec!["CREATING"]);
    let e = microvms(&stub)
        .wait_image(
            &image_arn("demo"),
            Duration::from_millis(10),
            Duration::ZERO,
            |_, _| {},
        )
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), "demo is still CREATING after 0 s");
}

#[tokio::test]
async fn wait_image_without_versions_has_no_builds() {
    let stub = Stub::start(|req| {
        if req.path.ends_with("/versions") {
            Resp::ok(json!({"items": []}))
        } else {
            Resp::ok(image("demo", "CREATED"))
        }
    });
    let mut builds_seen = usize::MAX;
    microvms(&stub)
        .wait_image(
            &image_arn("demo"),
            Duration::from_millis(10),
            Duration::from_secs(5),
            |_, b| builds_seen = b.len(),
        )
        .await
        .unwrap();
    assert_eq!(builds_seen, 0);
}

// ------------------------------------------------------------------------------- logs

fn logs_stub(handler: impl Fn(&Req) -> Resp + Send + Sync + 'static) -> Stub {
    Stub::start(move |req| {
        assert_eq!(req.target(), Some("FilterLogEvents"), "{}", req.path);
        handler(req)
    })
}

fn event(m: &str) -> Value {
    json!({"message": m, "timestamp": 1, "eventId": "e", "ingestionTime": 1, "logStreamName": "s"})
}

#[tokio::test]
async fn image_logs_pages_and_keeps_the_last_lines() {
    let n = Arc::new(AtomicUsize::new(0));
    let stub = logs_stub(move |_| {
        if n.fetch_add(1, Ordering::SeqCst) == 0 {
            Resp::ok(json!({"events": [event("one\n"), event("two")], "nextToken": "t"}))
        } else {
            Resp::ok(json!({"events": [event("three  \n"), json!({"timestamp": 1})]}))
        }
    });
    let vms = microvms(&stub);
    let lines = vms
        .image_logs("demo", SystemTime::UNIX_EPOCH + Duration::from_secs(5), 2)
        .await
        .unwrap();
    assert_eq!(lines, ["two", "three"]);
    let first = stub.requests()[0].json();
    assert_eq!(first["logGroupName"], "/aws/lambda-microvms/demo");
    assert_eq!(first["startTime"], 5000);
    assert_eq!(stub.requests()[1].json()["nextToken"], "t");
}

#[tokio::test]
async fn a_missing_log_group_is_no_lines_and_other_errors_are_errors() {
    let stub = logs_stub(|_| Resp::error(400, "ResourceNotFoundException", "no group"));
    let vms = microvms(&stub);
    assert!(
        vms.image_logs("demo", SystemTime::now(), 10)
            .await
            .unwrap()
            .is_empty()
    );
    let stub = logs_stub(|_| Resp::error(400, "AccessDeniedException", "no logs:Filter"));
    let e = microvms(&stub)
        .image_logs("demo", SystemTime::now(), 10)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("no logs:Filter"), "{e}");
}

#[tokio::test]
async fn image_logs_stops_paging_once_it_has_enough() {
    let stub = logs_stub(|_| {
        Resp::ok(json!({"events": [event("a"), event("b"), event("c")], "nextToken": "more"}))
    });
    let lines = microvms(&stub)
        .image_logs("demo", SystemTime::UNIX_EPOCH, 1)
        .await
        .unwrap();
    assert_eq!(lines, ["c"]);
    assert!(stub.requests().len() <= 2);
}
