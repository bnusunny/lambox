//! `lbx image`: the binary against local stand-ins for the MicroVMs API, S3 and CloudWatch
//! Logs.
#![cfg(target_os = "linux")]

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use support::*;

fn version(v: &str, state: &str, status: &str, reason: Option<&str>) -> Value {
    json!({"imageArn": image_arn("demo"), "imageVersion": v, "state": state,
           "status": status, "createdAt": 1_700_000_000, "stateReason": reason})
}

fn build(v: &str, state: &str, reason: Option<&str>) -> Value {
    json!({"imageArn": image_arn("demo"), "imageVersion": v, "buildId": "b-1",
           "buildState": state, "architecture": "ARM_64", "chipset": "GRAVITON",
           "chipsetGeneration": "3", "stateReason": reason, "createdAt": 1_700_000_000})
}

/// What the service has: whether the image exists, and the state it settles in.
struct World {
    exists: bool,
    settles: &'static str,
    /// VMs running from the image, as `ListMicrovms` shows them.
    vms: Vec<(&'static str, &'static str, &'static str)>,
    log_lines: Vec<&'static str>,
    /// The state the first `first_lists` calls of `ListMicrovmImages` show the image in.
    first_listed: &'static str,
    first_lists: usize,
}

impl Default for World {
    fn default() -> Self {
        Self {
            exists: true,
            settles: "CREATED",
            vms: Vec::new(),
            log_lines: vec!["step 1", "step 2"],
            first_listed: "CREATED",
            first_lists: 1,
        }
    }
}

fn service(w: World) -> Stub {
    let reads = Arc::new(AtomicUsize::new(0));
    let uploaded = Arc::new(Mutex::new(false));
    let exists = Arc::new(Mutex::new(w.exists));
    // The description of the last build request, which version 1.0 then carries.
    let listed = Arc::new(AtomicUsize::new(0));
    let stamped = Arc::new(Mutex::new(Value::Null));
    Stub::start(move |req| {
        // S3 and CloudWatch Logs come first: they are not under the API's version prefix.
        if req.target() == Some("FilterLogEvents") {
            return Resp::ok(json!({"events": w.log_lines.iter()
                .map(|m| json!({"message": m, "timestamp": 1})).collect::<Vec<_>>()}));
        }
        if req.path.starts_with("/bucket/") {
            return match req.method.as_str() {
                "HEAD" if *uploaded.lock().unwrap() => Resp::empty(200),
                "HEAD" => Resp::empty(404),
                _ => {
                    *uploaded.lock().unwrap() = true;
                    Resp::empty(200)
                }
            };
        }
        let imgs = format!("{API}/microvm-images");
        let one = format!("{imgs}/{}", image_arn("demo"));
        let vp = format!("{one}/versions");
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", p) if p == imgs => {
                if *exists.lock().unwrap() {
                    let first = listed.fetch_add(1, Ordering::SeqCst) < w.first_lists;
                    let state = if first { w.first_listed } else { "CREATED" };
                    Resp::ok(json!({"items": [image("demo", state)]}))
                } else {
                    Resp::ok(json!({"items": []}))
                }
            }
            ("POST", p) if p == imgs => {
                *stamped.lock().unwrap() = req.json()["description"].clone();
                *exists.lock().unwrap() = true;
                Resp::json(201, image("demo", "CREATING"))
            }
            ("PUT", p) if p == one => {
                *stamped.lock().unwrap() = req.json()["description"].clone();
                Resp::ok(image("demo", "UPDATING"))
            }
            ("GET", p) if p == one => {
                let n = reads.fetch_add(1, Ordering::SeqCst);
                let mut i = image("demo", if n == 0 { "CREATING" } else { w.settles });
                if w.settles.ends_with("_FAILED") {
                    i["latestFailedImageVersion"] = json!("2.0");
                }
                Resp::ok(i)
            }
            ("GET", p) if p == vp => {
                let mut v1 = version("1.0", "SUCCESSFUL", "ACTIVE", None);
                v1["description"] = stamped.lock().unwrap().clone();
                Resp::ok(json!({"items": [
                    v1,
                    version("2.0", "FAILED", "INACTIVE", Some("bad Dockerfile")),
                ]}))
            }
            ("GET", p) if p == format!("{vp}/2.0/builds") => {
                Resp::ok(json!({"items": [build("2.0", "FAILED", Some("exit 1")),
                                          build("2.0", "SUCCEEDED", None)]}))
            }
            ("PATCH", _) => Resp::ok(version("1.0", "SUCCESSFUL", "INACTIVE", None)),
            ("DELETE", _) => Resp::json(202, json!({})),
            ("GET", p) if p == format!("{API}/managed-microvm-images") => Resp::ok(
                json!({"items": [{"imageArn": "arn:aws:lambda:us-west-2:aws:microvm-image:al2023-1",
                                  "createdAt": 1, "updatedAt": 2}]}),
            ),
            ("GET", p) if p == format!("{API}/microvms") => Resp::ok(json!({"items": w.vms.iter()
                .map(|(id, state, ver)| json!({"microvmId": id, "state": state,
                    "imageArn": image_arn("demo"), "imageVersion": ver, "startedAt": 1}))
                .collect::<Vec<_>>()})),
            _ => Resp::error(404, "ResourceNotFoundException", &req.path),
        }
    })
}

/// A build context: a Dockerfile, a file, and a fake `lambox-init`.
fn context(dockerfile: &str) -> (std::path::PathBuf, String) {
    context_for(dockerfile, 183)
}

/// Like [`context`], with a `lambox-init` of ELF machine `machine` (183 aarch64, 62 x86_64).
fn context_for(dockerfile: &str, machine: u16) -> (std::path::PathBuf, String) {
    let dir = scratch("image-context");
    std::fs::write(dir.join("Dockerfile"), dockerfile).unwrap();
    std::fs::write(dir.join("app.txt"), "app").unwrap();
    let init = scratch("image-init").join("lambox-init");
    // The smallest static aarch64 ELF the packager accepts: a header with no program headers.
    let mut elf = vec![0u8; 64];
    elf[..4].copy_from_slice(b"\x7fELF");
    elf[4] = 2;
    elf[5] = 1;
    elf[18..20].copy_from_slice(&machine.to_le_bytes());
    elf[54..56].copy_from_slice(&56u16.to_le_bytes());
    std::fs::write(&init, elf).unwrap();
    (dir, init.display().to_string())
}

fn build_args<'a>(dir: &'a str, init: &'a str) -> Vec<&'a str> {
    vec![
        "image",
        "build",
        dir,
        "--name",
        "demo",
        "--build-role",
        "arn:aws:iam::123456789012:role/build",
        "--bucket",
        "bucket",
        "--lambox-init",
        init,
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn init_writes_a_starter_dockerfile_once() {
    let cp = service(World::default());
    let dir = scratch("image-init-dir").join("new");
    let arg = dir.display().to_string();
    let out = lbx(&cp, &["image", "init", &arg]).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        std::fs::read_to_string(dir.join("Dockerfile"))
            .unwrap()
            .contains("lambox-init")
    );
    let out = lbx(&cp, &["image", "init", &arg]).run().await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("exists; not overwriting it"),
        "{}",
        out.stderr
    );
    assert!(cp.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn build_packages_uploads_creates_the_image_and_waits() {
    let cp = service(World {
        exists: false,
        ..World::default()
    });
    let (dir, init) = context("FROM base\nCOPY lambox-init /x\n");
    let dir = dir.display().to_string();
    let mut args = build_args(&dir, &init);
    args.extend([
        "--env",
        "A=1",
        "--tag",
        "t=v",
        "--memory",
        "1024",
        "--privileged",
        "--description",
        "d",
        "--base-image",
        "arn:base",
        "--base-image-version",
        "2",
        "--kms-key",
        "arn:kms",
        "--egress-connector",
        "arn:nc",
        "--prefix",
        "/p/",
    ]);
    let out = lbx(&cp, &args).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.stdout.trim(), image_arn("demo"));
    for want in [
        "packaged 3 files",
        "uploaded s3://bucket/p/demo/",
        "creating image demo (CREATING)",
        "demo CREATED",
        "built demo version 1.0",
    ] {
        assert!(out.stderr.contains(want), "{want}: {}", out.stderr);
    }
    let created = cp
        .requests()
        .into_iter()
        .find(|r| r.method == "POST")
        .unwrap()
        .json();
    assert_eq!(created["environmentVariables"]["A"], "1");
    assert_eq!(created["tags"]["t"], "v");
    assert_eq!(created["resources"][0]["minimumMemoryInMiB"], 1024);
    assert_eq!(created["additionalOsCapabilities"][0], "ALL");
    assert_eq!(created["baseImageArn"], "arn:base");
    assert_eq!(created["kmsKeyIdentifier"], "arn:kms");
    assert!(
        created["codeArtifact"]["uri"]
            .as_str()
            .unwrap()
            .starts_with("s3://bucket/p/demo/")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn build_for_x86_64_takes_an_x86_64_lambox_init_and_asks_for_x86_64() {
    let cp = service(World {
        exists: false,
        ..World::default()
    });
    let (dir, init) = context_for("FROM base\nCOPY lambox-init /x\n", 62);
    let dir = dir.display().to_string();
    let mut args = build_args(&dir, &init);
    args.extend(["--arch", "x86_64"]);
    let out = lbx(&cp, &args).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let created = cp
        .requests()
        .into_iter()
        .find(|r| r.method == "POST")
        .unwrap()
        .json();
    assert_eq!(created["cpuConfigurations"][0]["architecture"], "X86_64");
}

#[tokio::test(flavor = "multi_thread")]
async fn build_refuses_a_lambox_init_of_the_other_architecture_before_calling_aws() {
    let cp = service(World::default());
    let dir = |d: &std::path::Path| d.display().to_string();
    // x86_64 binary, default arm64 image.
    let (d, init) = context_for("FROM base\n", 62);
    let d = dir(&d);
    let out = lbx(&cp, &build_args(&d, &init)).run().await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("built for x86_64") && out.stderr.contains("image is arm64"),
        "{}",
        out.stderr
    );
    // aarch64 binary, x86_64 image.
    let (d, init) = context_for("FROM base\n", 183);
    let d = dir(&d);
    let mut args = build_args(&d, &init);
    args.extend(["--arch", "x86_64"]);
    let out = lbx(&cp, &args).run().await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("built for aarch64") && out.stderr.contains("image is x86_64"),
        "{}",
        out.stderr
    );
    assert!(cp.requests().is_empty(), "nothing reached AWS");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_lambox_init_is_asked_for_in_the_images_architecture() {
    let cp = service(World::default());
    let (d, _) = context("FROM base\nCOPY lambox-init /x\n");
    let d = d.display().to_string();
    let base = [
        "image",
        "build",
        d.as_str(),
        "--name",
        "demo",
        "--build-role",
        "arn:r",
        "--bucket",
        "b",
    ];
    let out = lbx(&cp, &base).run().await;
    assert!(
        out.stderr.contains("static aarch64 lambox-init"),
        "{}",
        out.stderr
    );
    let mut x86 = base.to_vec();
    x86.extend(["--arch", "x86_64"]);
    let out = lbx(&cp, &x86).run().await;
    assert!(
        out.stderr.contains("static x86_64 lambox-init")
            && out.stderr.contains("--target x86_64-unknown-linux-musl"),
        "{}",
        out.stderr
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn build_of_an_existing_image_in_json_mode_reports_each_step() {
    let cp = service(World::default());
    let (dir, init) = context("FROM base\nCOPY lambox-init /x\n");
    let dir = dir.display().to_string();
    let mut args = vec!["--json"];
    args.extend(build_args(&dir, &init));
    let first = lbx(&cp, &args).run().await;
    assert_eq!(first.code, 0, "{}", first.stderr);
    let events: Vec<String> = first
        .json_lines()
        .iter()
        .map(|v| v["event"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        events,
        ["packaged", "uploaded", "requested", "state", "built"]
    );
    assert_eq!(first.json_lines()[2]["created"], false);
    // The same context again is already in S3.
    let again = lbx(&cp, &args).run().await;
    assert_eq!(again.json_lines()[1]["new"], false);
    assert!(cp.requests().iter().any(|r| r.method == "PUT"));
}

#[tokio::test(flavor = "multi_thread")]
async fn build_no_wait_returns_after_the_request() {
    let cp = service(World::default());
    let (dir, init) = context("FROM base\nCOPY lambox-init /x\n");
    let dir = dir.display().to_string();
    let mut args = build_args(&dir, &init);
    args.push("--no-wait");
    let out = lbx(&cp, &args).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.stdout, "");
    assert!(
        out.stderr.contains("building a new version of demo"),
        "{}",
        out.stderr
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_build_prints_the_builds_and_the_log_tail() {
    let cp = service(World {
        settles: "UPDATE_FAILED",
        ..World::default()
    });
    let (dir, init) = context("FROM base\nCOPY lambox-init /x\n");
    let dir = dir.display().to_string();
    let out = lbx(&cp, &build_args(&dir, &init)).run().await;
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert!(
        out.stderr
            .contains("version 2.0: build graviton3 FAILED: exit 1"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("the last 2 lines of the build log:"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("  | step 2"), "{}", out.stderr);
    assert!(
        out.stderr
            .contains("demo version 2.0 failed (UPDATE_FAILED)"),
        "{}",
        out.stderr
    );
    let mut args = vec!["--json"];
    args.extend(build_args(&dir, &init));
    let out = lbx(&cp, &args).run().await;
    let last = out.json_lines().pop().unwrap();
    assert_eq!(
        (last["event"].as_str(), last["version"].as_str()),
        (Some("failed"), Some("2.0"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn build_checks_its_arguments_before_calling_aws() {
    let cp = service(World::default());
    let (dir, init) = context("FROM base\n");
    let dir = dir.display().to_string();
    let with = |extra: &[&'static str]| {
        let mut a = build_args(&dir, &init);
        a.extend(extra);
        a
    };
    let out = lbx(&cp, &with(&["--memory", "64"])).run().await;
    assert!(
        out.stderr.contains("--memory 64 is not 128 to 32768 MiB"),
        "{}",
        out.stderr
    );
    let out = lbx(&cp, &with(&["--env", "NOEQ"])).run().await;
    assert!(
        out.stderr.contains("--env \"NOEQ\" is not KEY=VALUE"),
        "{}",
        out.stderr
    );
    let out = lbx(&cp, &with(&["--tag", "=v"])).run().await;
    assert!(
        out.stderr.contains("--tag \"=v\" is not KEY=VALUE"),
        "{}",
        out.stderr
    );
    let mut bad_name = build_args(&dir, &init);
    bad_name[4] = "bad name";
    let out = lbx(&cp, &bad_name).run().await;
    assert!(
        out.stderr.contains("image name \"bad name\""),
        "{}",
        out.stderr
    );
    let out = lbx(
        &cp,
        &[
            "image",
            "build",
            &dir,
            "--name",
            "demo",
            "--build-role",
            "arn:r",
            "--bucket",
            "bucket",
            "--lambox-init",
            "/nonexistent/init",
        ],
    )
    .run()
    .await;
    assert!(
        out.stderr.contains("cannot read /nonexistent/init"),
        "{}",
        out.stderr
    );
    assert!(cp.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn init_needs_no_region() {
    let cp = service(World::default());
    let dir = scratch("image-init-no-region").join("new");
    let arg = dir.display().to_string();
    let out = lbx(&cp, &["image", "init", &arg])
        .without("AWS_REGION")
        .run()
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(dir.join("Dockerfile").exists());
    assert!(cp.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lambox_base_dockerfile_needs_neither_a_flag_nor_a_warning() {
    let cp = service(World::default());
    let (dir, _) = context("FROM ghcr.io/bnusunny/lambox-base:0\nCOPY app.py /app/app.py\n");
    let dir = dir.display().to_string();
    let out = lbx(
        &cp,
        &[
            "image",
            "build",
            dir.as_str(),
            "--name",
            "demo",
            "--build-role",
            "arn:r",
            "--bucket",
            "bucket",
            "--no-wait",
        ],
    )
    .run()
    .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(!out.stderr.contains("warning"), "{}", out.stderr);
    assert!(out.stderr.contains("packaged 2 files"), "{}", out.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn build_needs_lambox_init_unless_the_dockerfile_brings_it() {
    let cp = service(World::default());
    let (dir, _) = context("FROM base\nRUN something\n");
    let dir = dir.display().to_string();
    let base = [
        "image",
        "build",
        dir.as_str(),
        "--name",
        "demo",
        "--build-role",
        "arn:r",
        "--bucket",
        "bucket",
    ];
    let out = lbx(&cp, &base).run().await;
    assert!(
        out.stderr.contains("give --lambox-init PATH"),
        "{}",
        out.stderr
    );
    let mut args = base.to_vec();
    args.extend(["--no-lambox-init", "--no-wait"]);
    let out = lbx(&cp, &args).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stderr.contains("does not mention lambox-init"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("packaged 2 files"), "{}", out.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn images_are_listed_shown_and_their_versions_listed() {
    let cp = service(World::default());
    let out = lbx(&cp, &["image", "list"]).run().await;
    assert!(out.stdout.starts_with("demo"), "{}", out.stdout);
    assert!(
        out.stdout.contains("CREATED") && out.stdout.contains("active 1.0"),
        "{}",
        out.stdout
    );
    let out = lbx(&cp, &["--json", "image", "list"]).run().await;
    assert_eq!(out.json_lines()[0]["imageArn"], image_arn("demo"));
    let out = lbx(&cp, &["image", "list", "--managed"]).run().await;
    assert_eq!(
        out.stdout.trim(),
        "arn:aws:lambda:us-west-2:aws:microvm-image:al2023-1"
    );
    let out = lbx(&cp, &["--json", "image", "list", "--managed"])
        .run()
        .await;
    assert!(
        out.json_lines()[0]["imageArn"]
            .as_str()
            .unwrap()
            .ends_with("al2023-1")
    );

    let out = lbx(&cp, &["image", "get", "demo"]).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stdout
            .contains("  version 2.0: build graviton3 FAILED: exit 1"),
        "{}",
        out.stdout
    );
    let out = lbx(&cp, &["--json", "image", "get", "demo"]).run().await;
    let lines = out.json_lines();
    assert_eq!(lines[0]["name"], "demo");
    assert_eq!(lines[1]["chipset"], "graviton3");

    let out = lbx(&cp, &["image", "versions", "demo"]).run().await;
    assert!(out.stdout.contains("1.0   SUCCESSFUL"), "{}", out.stdout);
    assert!(out.stdout.contains("bad Dockerfile"), "{}", out.stdout);
    let out = lbx(&cp, &["--json", "image", "versions", "demo"])
        .run()
        .await;
    assert_eq!(out.json_lines()[1]["reason"], "bad Dockerfile");
}

#[tokio::test(flavor = "multi_thread")]
async fn logs_print_the_build_log_once() {
    let cp = service(World::default());
    let out = lbx(
        &cp,
        &["image", "logs", "demo", "--since", "5", "--lines", "10"],
    )
    .run()
    .await;
    assert_eq!(out.stdout, "step 1\nstep 2\n");
    let first = cp
        .requests()
        .into_iter()
        .find(|r| r.target() == Some("FilterLogEvents"))
        .unwrap()
        .json();
    assert_eq!(first["logGroupName"], "/aws/lambda-microvms/demo");
}

#[tokio::test(flavor = "multi_thread")]
async fn logs_follow_keeps_printing_new_lines_until_interrupted() {
    let cp = service(World::default());
    let mut child = lbx(&cp, &["image", "logs", "demo", "--follow"]).spawn();
    let mut out = std::io::BufReader::new(child.take_stdout());
    let mut line = String::new();
    tokio::task::block_in_place(|| {
        std::io::BufRead::read_line(&mut out, &mut line).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
    });
    assert_eq!(line, "step 1\n");
    child.signal("INT");
    assert_eq!(tokio::task::block_in_place(|| child.wait_code()), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn retire_and_restore_change_a_versions_status() {
    let cp = service(World::default());
    let out = lbx(&cp, &["image", "retire", "demo", "1"]).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stderr.contains("demo version 1 is INACTIVE"),
        "{}",
        out.stderr
    );
    let out = lbx(&cp, &["image", "restore", "demo", "1"]).run().await;
    assert!(
        out.stderr.contains("demo version 1 is ACTIVE"),
        "{}",
        out.stderr
    );
    let patches: Vec<Value> = cp
        .requests()
        .into_iter()
        .filter(|r| r.method == "PATCH")
        .map(|r| r.json())
        .collect();
    assert_eq!(patches[0]["status"], "INACTIVE");
    assert_eq!(patches[1]["status"], "ACTIVE");
    let out = lbx(&cp, &["image", "retire", "demo", "9"]).run().await;
    assert!(
        out.stderr.contains("has no version \"9\""),
        "{}",
        out.stderr
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_asks_first_and_names_the_vms_that_run_from_the_image() {
    let cp = service(World {
        vms: vec![
            ("m-1", "RUNNING", "1.0"),
            ("m-2", "TERMINATED", "1.0"),
            ("m-3", "RUNNING", "2.0"),
        ],
        ..World::default()
    });
    let out = lbx(&cp, &["image", "delete", "demo"])
        .stdin(b"n\n")
        .run()
        .await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr
            .contains("VMs from the image demo and all its versions: m-1 (RUNNING), m-3 (RUNNING)"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("not deleted"), "{}", out.stderr);
    assert!(!cp.requests().iter().any(|r| r.method == "DELETE"));

    let out = lbx(&cp, &["image", "delete", "demo"])
        .stdin(b"y\n")
        .run()
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stderr
            .contains("deleting the image demo and all its versions"),
        "{}",
        out.stderr
    );
    assert_eq!(
        cp.requests()
            .iter()
            .filter(|r| r.method == "DELETE")
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_of_one_version_with_yes_skips_the_question() {
    let cp = service(World {
        vms: vec![("m-1", "RUNNING", "1.0"), ("m-3", "RUNNING", "2.0")],
        ..World::default()
    });
    let out = lbx(&cp, &["image", "delete", "demo", "--version", "2", "--yes"])
        .run()
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stderr
            .contains("VMs from demo version 2.0: m-3 (RUNNING)"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("deleting demo version 2.0"),
        "{}",
        out.stderr
    );
    let del = cp
        .requests()
        .into_iter()
        .find(|r| r.method == "DELETE")
        .unwrap();
    assert!(del.path.ends_with("/versions/2.0"), "{}", del.path);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_remaining_image_commands_print_json_events() {
    let cp = service(World {
        vms: vec![("m-1", "RUNNING", "1.0")],
        ..World::default()
    });
    let lines = |out: &Output| -> Vec<Value> {
        out.stdout
            .lines()
            .map(|l| serde_json::from_str(l).expect(l))
            .collect()
    };
    let dir = scratch("image-init-json").join("new");
    let arg = dir.display().to_string();
    let out = lbx(&cp, &["--json", "image", "init", &arg]).run().await;
    assert_eq!(
        lines(&out),
        [json!({"event": "initialized", "dockerfile": format!("{arg}/Dockerfile")})]
    );
    let out = lbx(&cp, &["--json", "image", "retire", "demo", "1"])
        .run()
        .await;
    assert_eq!(
        lines(&out),
        [json!({"event": "retired", "image": "demo", "version": "1"})]
    );
    let out = lbx(&cp, &["--json", "image", "restore", "demo", "1"])
        .run()
        .await;
    assert_eq!(
        lines(&out),
        [json!({"event": "restored", "image": "demo", "version": "1"})]
    );
    let out = lbx(&cp, &["--json", "image", "logs", "demo"]).run().await;
    assert_eq!(
        lines(&out),
        [
            json!({"event": "log", "line": "step 1"}),
            json!({"event": "log", "line": "step 2"})
        ]
    );
    let out = lbx(&cp, &["--json", "image", "delete", "demo", "--yes"])
        .run()
        .await;
    assert_eq!(
        lines(&out),
        [json!({"event": "deleting", "image": "demo", "version": null})]
    );
    // Declined: exit 1 with the error object on stderr and nothing on stdout.
    let out = lbx(&cp, &["--json", "image", "delete", "demo"])
        .stdin(b"n\n")
        .run()
        .await;
    assert_eq!((out.code, out.stdout.as_str()), (1, ""));
    let err = out.stderr.lines().last().unwrap();
    let v: Value = serde_json::from_str(err).expect(err);
    assert_eq!(
        (v["code"].as_str(), v["message"].as_str()),
        (Some("E_INVALID"), Some("not deleted"))
    );
    // A version that does not exist is a not-found.
    let out = lbx(&cp, &["--json", "image", "retire", "demo", "9"])
        .run()
        .await;
    assert_eq!(out.code, 6, "{}", out.stderr);
    assert_eq!(out.stdout, "");
}

fn requests_of(cp: &Stub, method: &str) -> usize {
    cp.requests()
        .iter()
        .filter(|r| r.method == method && !r.path.starts_with("/bucket/"))
        .count()
}

#[tokio::test(flavor = "multi_thread")]
async fn ensure_builds_once_then_reuses_the_version_until_an_input_changes() {
    let cp = service(World::default());
    let (dir, init) = context("FROM base\nCOPY lambox-init /x\n");
    let dir = dir.display().to_string();
    let args = |extra: &[&'static str]| {
        let mut a = vec!["--json", "image", "ensure"];
        a.extend(&build_args(&dir, &init)[2..]);
        a.extend(extra);
        a.into_iter().map(String::from).collect::<Vec<_>>()
    };
    let run = |a: Vec<String>| {
        let a: Vec<&str> = a.iter().map(String::as_str).collect();
        let cmd = lbx(&cp, &a);
        async move { cmd.run().await }
    };

    // Nothing carries the fingerprint yet: a new version is built and stamped.
    let first = run(args(&["--description", "mine"])).await;
    assert_eq!(first.code, 0, "{}", first.stderr);
    assert_eq!(requests_of(&cp, "PUT"), 1);
    let events = first.json_lines();
    let built = events.last().unwrap();
    assert_eq!(built["event"], "built");
    let fp = built["fingerprint"].as_str().unwrap().to_string();
    let put = cp
        .requests()
        .into_iter()
        .find(|r| r.method == "PUT" && !r.path.starts_with("/bucket/"))
        .unwrap()
        .json();
    assert_eq!(put["description"], format!("mine lbx-fp:{fp}"));

    // The same inputs: the version is reused. No upload, no build request.
    let before = cp.requests().len();
    let second = run(args(&["--description", "different words"])).await;
    assert_eq!(second.code, 0, "{}", second.stderr);
    let events = second.json_lines();
    let reused = events.last().unwrap();
    assert_eq!(reused["event"], "reused");
    assert_eq!(reused["version"], "1.0");
    assert_eq!(reused["fingerprint"], fp.as_str());
    assert_eq!(reused["image"], image_arn("demo"));
    assert!(events.iter().all(|e| e["event"] != "uploaded"));
    let new: Vec<_> = cp.requests().into_iter().skip(before).collect();
    assert!(
        new.iter()
            .all(|r| r.method == "GET" && !r.path.starts_with("/bucket/")),
        "only reads: {:?}",
        new.iter().map(|r| (&r.method, &r.path)).collect::<Vec<_>>()
    );

    // Each build input that differs builds again.
    for extra in [
        &["--memory", "1024"][..],
        &["--arch", "x86_64"],
        &["--privileged"],
    ] {
        let puts = requests_of(&cp, "PUT");
        let mut a = args(extra);
        if extra[0] == "--arch" {
            // An x86_64 image needs an x86_64 lambox-init.
            let (_, init64) = context_for("FROM base\n", 62);
            let i = a.iter().position(|x| x == &init).unwrap();
            a[i] = init64;
        }
        let out = run(a).await;
        assert_eq!(out.code, 0, "{extra:?}: {}", out.stderr);
        assert_eq!(requests_of(&cp, "PUT"), puts + 1, "{extra:?} builds");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ensure_in_text_mode_prints_the_image_and_says_which_version() {
    let cp = service(World::default());
    let (dir, init) = context("FROM base\nCOPY lambox-init /x\n");
    let dir = dir.display().to_string();
    let mut args = build_args(&dir, &init);
    args[1] = "ensure";
    let built = lbx(&cp, &args).run().await;
    assert_eq!(built.code, 0, "{}", built.stderr);
    assert_eq!(built.stdout.trim(), format!("{} 1.0", image_arn("demo")));
    let out = lbx(&cp, &args).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.stdout.trim(), format!("{} 1.0", image_arn("demo")));
    assert!(
        out.stderr.contains("reusing demo version 1.0"),
        "{}",
        out.stderr
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ensure_refuses_no_wait_before_calling_aws() {
    let cp = service(World::default());
    let (dir, init) = context("FROM base\nCOPY lambox-init /x\n");
    let dir = dir.display().to_string();
    let mut args = build_args(&dir, &init);
    args[1] = "ensure";
    args.push("--no-wait");
    let out = lbx(&cp, &args).run().await;
    assert_eq!(out.code, 2, "{}", out.stderr);
    assert!(out.stderr.contains("--no-wait"), "{}", out.stderr);
    assert!(cp.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn ensure_waits_for_an_image_that_is_still_building_before_it_decides() {
    let cp = service(World {
        first_listed: "UPDATING",
        ..World::default()
    });
    let (dir, init) = context("FROM base\nCOPY lambox-init /x\n");
    let dir = dir.display().to_string();
    let mut args = vec!["--json", "image", "ensure"];
    args.extend(&build_args(&dir, &init)[2..]);
    let out = lbx(&cp, &args).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let events: Vec<String> = out
        .json_lines()
        .iter()
        .map(|v| v["event"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        events[..3],
        ["packaged", "waiting", "uploaded"],
        "{events:?}"
    );
    assert_eq!(requests_of(&cp, "PUT"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn ensure_reuses_nothing_from_an_image_being_deleted() {
    let cp = service(World {
        first_listed: "DELETING",
        first_lists: 2,
        ..World::default()
    });
    let (dir, init) = context("FROM base\nCOPY lambox-init /x\n");
    let dir = dir.display().to_string();
    let mut args = build_args(&dir, &init);
    args[1] = "ensure";
    let out = lbx(&cp, &args).run().await;
    assert_ne!(out.code, 0, "{}", out.stderr);
    assert!(out.stderr.contains("is being deleted"), "{}", out.stderr);
    assert!(
        !cp.requests().iter().any(|r| r.path.ends_with("/versions")),
        "no versions read"
    );
}
