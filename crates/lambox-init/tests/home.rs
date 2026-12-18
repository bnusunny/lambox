//! The home through the HTTP surface, and the capability helper as a real process. The mount
//! itself needs a VM (`tools/e2e/`); here `mount` is replaced, and tar and the compressors are
//! real.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use lambox_init::config::Config;
use lambox_init::home::{Home, Output, Runner, SysRunner};
use lambox_init::state::Shared;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Real tar, a `mount` that succeeds and leaves the mount point a plain directory.
struct NoMount;

impl Runner for NoMount {
    fn run(&self, _argv: &[String], _timeout: Duration) -> io::Result<Output> {
        Ok(Output {
            ok: true,
            stderr: String::new(),
        })
    }
    fn pipeline(
        &self,
        stages: &[Vec<String>],
        stdin: Option<&Path>,
        stdout: Option<&Path>,
    ) -> io::Result<Output> {
        SysRunner.pipeline(stages, stdin, stdout)
    }
    fn which(&self, program: &str) -> Option<PathBuf> {
        SysRunner.which(program)
    }
}

/// Like `NoMount`, and it keeps every command it was asked to run.
struct Recording(std::sync::Mutex<Vec<Vec<String>>>);

impl Runner for Recording {
    fn run(&self, argv: &[String], _timeout: Duration) -> io::Result<Output> {
        self.0.lock().unwrap().push(argv.to_vec());
        Ok(Output {
            ok: true,
            stderr: String::new(),
        })
    }
    fn pipeline(
        &self,
        stages: &[Vec<String>],
        stdin: Option<&Path>,
        stdout: Option<&Path>,
    ) -> io::Result<Output> {
        self.0.lock().unwrap().extend(stages.iter().cloned());
        SysRunner.pipeline(stages, stdin, stdout)
    }
    fn which(&self, program: &str) -> Option<PathBuf> {
        SysRunner.which(program)
    }
}

async fn start(runner: Option<Arc<dyn Runner>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = Config {
        port,
        ..Config::default()
    };
    let mut shared = Shared::new(config);
    if let Some(runner) = runner {
        shared.home = Home::with_runner(runner);
    }
    tokio::spawn(lambox_init::serve(Arc::new(shared), listener));
    let run = serde_json::json!({ "microvmId": "microvm-test" }).to_string();
    assert_eq!(
        call(port, "POST", "/aws/lambda-microvms/runtime/v1/run", &run)
            .await
            .0,
        200
    );
    port
}

async fn call(port: u16, method: &str, path: &str, body: &str) -> (u16, serde_json::Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let status = raw.split(' ').nth(1).unwrap().parse().unwrap();
    let text = raw.split("\r\n\r\n").nth(1).unwrap_or("");
    (
        status,
        serde_json::from_str(text).unwrap_or(serde_json::Value::Null),
    )
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lambox-home-it-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn body(base: &Path) -> String {
    serde_json::json!({
        "fs": "fs-0123",
        "home_id": "crew-1",
        "path": base.join("home"),
        "mount_path": base.join("mnt"),
        "state_dir": base.join("state"),
        "flush_interval_seconds": 0,
    })
    .to_string()
}

#[tokio::test]
async fn there_is_no_home_until_one_is_set_up() {
    let port = start(None).await;
    let (status, body) = call(port, "GET", "/v1/home", "").await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["code"], "E_FS_NOT_FOUND");
    let (status, _) = call(port, "POST", "/v1/home/flush", "").await;
    assert_eq!(status, 404);
    let (_, health) = call(port, "GET", "/v1/health", "").await;
    assert!(
        health["features"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f == "home")
    );
}

#[tokio::test]
async fn a_bad_spec_is_refused_before_anything_is_mounted() {
    let port = start(None).await;
    let (status, body) = call(port, "PUT", "/v1/home", "not json").await;
    assert_eq!(
        (status, body["code"].as_str()),
        (400, Some("E_BAD_REQUEST"))
    );
    let (status, body) = call(
        port,
        "PUT",
        "/v1/home",
        r#"{"fs":"-o","home_id":"x","path":"/srv/home"}"#,
    )
    .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (400, Some("E_BAD_REQUEST"))
    );
    assert_eq!(call(port, "GET", "/v1/home", "").await.0, 404);
}

#[tokio::test]
async fn a_home_is_set_up_flushed_and_reported() {
    let base = scratch("flow");
    let port = start(Some(Arc::new(NoMount))).await;
    let (status, info) = call(port, "PUT", "/v1/home", &body(&base)).await;
    assert_eq!(status, 200, "{info}");
    assert_eq!(info["mode"], "tar");
    assert_eq!(info["cap_dropped"], false);
    std::fs::write(base.join("home/a.txt"), "a").unwrap();
    let (status, flush) = call(port, "POST", "/v1/home/flush", "").await;
    assert_eq!(status, 200, "{flush}");
    assert_eq!(flush["written"], true);
    let (_, got) = call(port, "GET", "/v1/home", "").await;
    assert_eq!(got["last_flush"]["generation"], flush["generation"]);
    // Again: the same answer. Another home: a conflict.
    assert_eq!(call(port, "PUT", "/v1/home", &body(&base)).await.0, 200);
    let other = body(&base).replace("crew-1", "crew-2");
    let (status, err) = call(port, "PUT", "/v1/home", &other).await;
    assert_eq!(
        (status, err["code"].as_str()),
        (409, Some("E_HOME_CONFLICT"))
    );
}

#[tokio::test]
async fn an_overlay_home_mounts_with_metacopy_and_flushes_a_sparse_archive() {
    let base = scratch("metacopy");
    std::fs::create_dir_all(base.join("home")).unwrap();
    std::fs::write(base.join("home/seed.txt"), "s").unwrap();
    let rec = Arc::new(Recording(Default::default()));
    let port = start(Some(rec.clone())).await;
    let spec = body(&base).replace(
        "\"flush_interval",
        "\"mode\": \"overlay\", \"flush_interval",
    );
    let (status, info) = call(port, "PUT", "/v1/home", &spec).await;
    assert_eq!(status, 200, "{info}");
    assert_eq!(info["mode"], "overlay");
    assert_eq!(info["cap_dropped"], true);
    std::fs::write(base.join("state/crew-1/upper/new.txt"), "n").unwrap();
    let (status, flush) = call(port, "POST", "/v1/home/flush", "").await;
    assert_eq!(status, 200, "{flush}");
    let seen = rec.0.lock().unwrap().clone();
    let mount = seen
        .iter()
        .find(|c| c.iter().any(|a| a == "overlay"))
        .expect("an overlay mount");
    assert!(
        mount.iter().any(|a| a.ends_with(",metacopy=on")),
        "{mount:?}"
    );
    let tar = seen
        .iter()
        .find(|c| c[0] == "tar" && c.iter().any(|a| a == "-cf"))
        .expect("a tar flush");
    assert!(tar.iter().any(|a| a == "--sparse"), "{tar:?}");
}

async fn last_generation(port: u16) -> Option<String> {
    let (_, got) = call(port, "GET", "/v1/home", "").await;
    got["last_flush"]["generation"].as_str().map(String::from)
}

#[tokio::test]
async fn suspend_and_terminate_flush_what_changed() {
    let base = scratch("hooks");
    let port = start(Some(Arc::new(NoMount))).await;
    assert_eq!(call(port, "PUT", "/v1/home", &body(&base)).await.0, 200);
    std::fs::write(base.join("home/a.txt"), "a").unwrap();
    let hooks = "/aws/lambda-microvms/runtime/v1";
    assert_eq!(
        call(port, "POST", &format!("{hooks}/suspend"), "").await.0,
        200
    );
    let first = last_generation(port).await.expect("suspend flushed");
    assert_eq!(
        call(port, "POST", &format!("{hooks}/resume"), "").await.0,
        200
    );
    // Nothing changed: no new generation. Then a change, and terminate flushes it.
    assert_eq!(
        call(port, "POST", &format!("{hooks}/suspend"), "").await.0,
        200
    );
    assert_eq!(last_generation(port).await.as_deref(), Some(first.as_str()));
    assert_eq!(
        call(port, "POST", &format!("{hooks}/resume"), "").await.0,
        200
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    std::fs::write(base.join("home/b.txt"), "b").unwrap();
    assert_eq!(
        call(port, "POST", &format!("{hooks}/terminate"), "")
            .await
            .0,
        200
    );
    assert_ne!(last_generation(port).await.as_deref(), Some(first.as_str()));
}

#[tokio::test]
async fn the_timer_flushes_a_changed_home() {
    let base = scratch("timer");
    let port = start(Some(Arc::new(NoMount))).await;
    let timed = body(&base).replace(
        "\"flush_interval_seconds\":0",
        "\"flush_interval_seconds\":1",
    );
    assert_eq!(call(port, "PUT", "/v1/home", &timed).await.0, 200);
    std::fs::write(base.join("home/a.txt"), "a").unwrap();
    for _ in 0..40 {
        if last_generation(port).await.is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the timer never flushed");
}

#[tokio::test]
async fn a_home_with_no_timer_is_only_flushed_on_request() {
    let base = scratch("notimer");
    let port = start(Some(Arc::new(NoMount))).await;
    assert_eq!(call(port, "PUT", "/v1/home", &body(&base)).await.0, 200);
    std::fs::write(base.join("home/a.txt"), "a").unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(last_generation(port).await, None);
}

fn init(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_lambox-init"))
        .arg(lambox_init::home::CAP_EXEC_ARG)
        .args(args)
        .output()
        .unwrap()
}

fn status_field(field: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find_map(|l| l.strip_prefix(field)).unwrap();
    u64::from_str_radix(line.trim(), 16).unwrap()
}

#[test]
fn the_helper_refuses_to_run_while_the_capability_can_still_be_used() {
    // Without --drop it only checks. A test process that still has the bit must be refused.
    let has = status_field("CapBnd:") >> 2 & 1 == 1;
    let out = init(&["--", "true"]);
    assert_eq!(out.status.code(), Some(if has { 98 } else { 0 }));
    if has {
        assert!(String::from_utf8_lossy(&out.stderr).contains("refusing"));
    }
}

#[test]
fn the_helper_drops_the_capability_then_runs_the_command() {
    let can_drop = status_field("CapEff:") >> 8 & 1 == 1;
    let out = init(&["--drop", "--", "sh", "-c", "grep CapBnd /proc/self/status"]);
    if !can_drop {
        // Not root: the drop itself is refused, and nothing runs.
        assert_eq!(out.status.code(), Some(97));
        assert!(out.stdout.is_empty());
        return;
    }
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    let bits = u64::from_str_radix(text.split_whitespace().nth(1).unwrap(), 16).unwrap();
    assert_eq!(bits >> 2 & 1, 0, "{text}");
}

#[test]
fn the_helper_runs_through_setpriv_when_it_is_there() {
    // setpriv clears the bit when it can; either way the helper's check decides.
    if SysRunner.which("setpriv").is_none() || status_field("CapEff:") >> 8 & 1 == 0 {
        return;
    }
    let exe = env!("CARGO_BIN_EXE_lambox-init");
    let out = Command::new("setpriv")
        .args(["--bounding-set=-dac_read_search", exe])
        .arg(lambox_init::home::CAP_EXEC_ARG)
        .args(["--", "true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
}
