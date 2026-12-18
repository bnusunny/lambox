//! Helpers for the CLI tests: run the `lbx` binary against local stand-ins for AWS and for a
//! VM's daemon.
#![allow(dead_code)]

#[path = "../../../lambox/tests/support/aws_stub.rs"]
pub mod aws_stub;
pub mod fake_vm;

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[allow(unused_imports)]
pub use aws_stub::{Req, Resp, Stub};
use serde_json::{Value, json};

pub const API: &str = "/2025-09-09";
pub const ACCOUNT_ARN: &str = "arn:aws:lambda:us-west-2:123456789012";

pub fn image_arn(name: &str) -> String {
    format!("{ACCOUNT_ARN}:microvm-image:{name}")
}

pub fn image(name: &str, state: &str) -> Value {
    json!({"imageArn": image_arn(name), "name": name, "state": state,
           "latestActiveImageVersion": "1.0", "createdAt": 1_700_000_000})
}

pub fn vm(id: &str, state: &str, endpoint: &str) -> Value {
    json!({"microvmId": id, "state": state, "endpoint": endpoint,
           "imageArn": image_arn("demo"), "imageVersion": "1.0",
           "executionRoleArn": "arn:aws:iam::123456789012:role/exec",
           "maximumDurationInSeconds": 3600, "startedAt": 1_700_000_000})
}

/// A scratch directory of this test run.
pub fn scratch(name: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "lbx-cli-{name}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The control plane of one VM, `m-1`, that lives at `endpoint`. The VM is `RUNNING` until it
/// is suspended or terminated.
pub fn control_plane(endpoint: String) -> Stub {
    control_plane_with(endpoint, false)
}

/// Like `control_plane`; with `sticky`, terminating the VM leaves it `RUNNING`, so one stand-in
/// serves several runs.
pub fn control_plane_with(endpoint: String, sticky: bool) -> Stub {
    let state = Arc::new(Mutex::new("RUNNING".to_string()));
    Stub::start(move |req| {
        let p = req.path.as_str();
        let vmp = format!("{API}/microvms");
        let imgs = format!("{API}/microvm-images");
        match (req.method.as_str(), p) {
            ("POST", p) if p == vmp => {
                let mut v = vm("m-1", "PENDING", &endpoint);
                v["endpoint"] = json!(endpoint);
                Resp::ok(v)
            }
            ("GET", p) if p == vmp => Resp::ok(json!({"items": [
                {"microvmId": "m-1", "state": state.lock().unwrap().clone(),
                 "imageArn": image_arn("demo"), "imageVersion": "1.0", "startedAt": 1_700_000_000}
            ]})),
            ("GET", p) if p == format!("{vmp}/m-1") => {
                Resp::ok(vm("m-1", &state.lock().unwrap(), &endpoint))
            }
            ("POST", p) if p == format!("{vmp}/m-1/suspend") => {
                *state.lock().unwrap() = "SUSPENDED".into();
                Resp::ok(vm("m-1", "SUSPENDING", &endpoint))
            }
            ("POST", p) if p == format!("{vmp}/m-1/resume") => {
                *state.lock().unwrap() = "RUNNING".into();
                Resp::ok(vm("m-1", "RESUMING", &endpoint))
            }
            ("DELETE", p) if p == format!("{vmp}/m-1") => {
                if !sticky {
                    *state.lock().unwrap() = "TERMINATED".into();
                }
                Resp::ok(vm("m-1", "TERMINATING", &endpoint))
            }
            ("POST", p) if p == format!("{vmp}/m-1/auth-token") => {
                Resp::ok(json!({"authToken": {"X-aws-proxy-auth": "tok"}}))
            }
            ("GET", p) if p == imgs => Resp::ok(
                json!({"items": [image("demo", "CREATED"), image("lambox-home", "CREATED")]}),
            ),
            _ => Resp::error(
                404,
                "ResourceNotFoundException",
                &format!("{} {p}", req.method),
            ),
        }
    })
}

pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    /// Each stdout line that is JSON.
    pub fn json_lines(&self) -> Vec<Value> {
        self.stdout
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }
}

/// One run of the `lbx` binary.
pub struct Lbx {
    args: Vec<String>,
    env: Vec<(String, String)>,
    unset: Vec<String>,
    stdin: Option<Vec<u8>>,
    url: String,
    cwd: Option<PathBuf>,
}

pub fn lbx(stub: &Stub, args: &[&str]) -> Lbx {
    Lbx {
        args: args.iter().map(|s| s.to_string()).collect(),
        env: Vec::new(),
        unset: Vec::new(),
        stdin: None,
        url: stub.url.clone(),
        cwd: None,
    }
}

impl Lbx {
    pub fn env(mut self, k: &str, v: impl AsRef<str>) -> Self {
        self.env.push((k.into(), v.as_ref().into()));
        self
    }

    /// Run without environment variable `k`.
    pub fn without(mut self, k: &str) -> Self {
        self.unset.push(k.into());
        self
    }

    pub fn stdin(mut self, data: &[u8]) -> Self {
        self.stdin = Some(data.to_vec());
        self
    }

    pub fn cwd(mut self, dir: &std::path::Path) -> Self {
        self.cwd = Some(dir.to_path_buf());
        self
    }

    /// `lbx` with these arguments and the environment that points it at the stand-ins.
    pub fn command(&self) -> std::process::Command {
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_lbx"));
        c.args(&self.args);
        for k in [
            "LAMBOX_EXECUTION_ROLE",
            "LAMBOX_BUILD_ROLE",
            "LAMBOX_IMAGE_BUCKET",
            "LAMBOX_INIT_BIN",
            "LAMBOX_GIT_VENDOR",
            "LAMBOX_SESSION_ROLE",
            "LAMBOX_OUTPUT_MODE",
            "LAMBOX_CONTEXT_FILE",
            "SAM_OUTPUT_MODE",
            "SAM_CONTEXT_FILE",
            "SAM_PLUGIN_API",
            "KIRO_API_KEY",
            "AWS_PROFILE",
            "AWS_DEFAULT_PROFILE",
        ] {
            c.env_remove(k);
        }
        c.env("AWS_ENDPOINT_URL", &self.url)
            .env("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE")
            .env("AWS_SECRET_ACCESS_KEY", "fake-secret")
            .env("AWS_REGION", "us-west-2")
            .env("AWS_EC2_METADATA_DISABLED", "true")
            .env("AWS_CONFIG_FILE", "/nonexistent/aws-config")
            .env(
                "AWS_SHARED_CREDENTIALS_FILE",
                "/nonexistent/aws-credentials",
            )
            .env("NO_COLOR", "1");
        for (k, v) in &self.env {
            c.env(k, v);
        }
        for k in &self.unset {
            c.env_remove(k);
        }
        if let Some(d) = &self.cwd {
            c.current_dir(d);
        }
        c
    }

    /// The command to start: `lbx` under a shell that records its pid and exit status in
    /// files. The VM's daemon runs in this process and reaps every child of it, so a child's
    /// own status cannot be relied on.
    fn wrapped(&self) -> (std::process::Command, PathBuf, PathBuf) {
        let dir = scratch("proc");
        let (pid, code) = (dir.join("pid"), dir.join("code"));
        let mut c = std::process::Command::new("/bin/sh");
        c.arg("-c")
            // A background job's stdin is /dev/null before its own redirections (POSIX; dash
            // does it), so the input is passed on through fd 3.
            .arg("exec 3<&0; exe=$1; shift; \"$exe\" \"$@\" <&3 3<&- & echo $! > \"$PIDF\"; wait $!; echo $? > \"$CODEF\"")
            .arg("sh")
            .arg(env!("CARGO_BIN_EXE_lbx"))
            .args(&self.args)
            .env("PIDF", &pid)
            .env("CODEF", &code);
        let inner = self.command();
        for (k, v) in inner.get_envs() {
            match v {
                Some(v) => c.env(k, v),
                None => c.env_remove(k),
            };
        }
        if let Some(d) = &self.cwd {
            c.current_dir(d);
        }
        (c, pid, code)
    }

    /// Start it, to signal it while it runs.
    pub fn spawn(self) -> Spawned {
        let (mut c, pid, code) = self.wrapped();
        c.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null());
        let child = c.spawn().expect("spawn lbx");
        Spawned {
            child,
            pid_file: pid,
            code_file: code,
        }
    }

    /// Run to the end. Blocks, so a test that serves from its own runtime must use `run`.
    pub fn run_blocking(self) -> Output {
        let stdin = self.stdin.clone();
        let (mut c, _, code) = self.wrapped();
        c.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        let mut child = c.spawn().expect("spawn lbx");
        if let Some(data) = stdin {
            use std::io::Write;
            let mut pipe = child.stdin.take().unwrap();
            std::thread::spawn(move || {
                let _ = pipe.write_all(&data);
            });
        }
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let err = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = std::io::Read::read_to_end(&mut stderr, &mut buf);
            buf
        });
        let mut out = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout, &mut out);
        let err = err.join().unwrap();
        let _ = child.wait();
        Output {
            code: read_code(&code),
            stdout: String::from_utf8_lossy(&out).into_owned(),
            stderr: String::from_utf8_lossy(&err).into_owned(),
        }
    }

    /// Run to the end without blocking the runtime that serves the VM.
    pub async fn run(self) -> Output {
        tokio::task::spawn_blocking(move || self.run_blocking())
            .await
            .unwrap()
    }
}

fn read_code(file: &std::path::Path) -> i32 {
    for _ in 0..200 {
        if let Ok(text) = std::fs::read_to_string(file)
            && let Ok(code) = text.trim().parse()
        {
            return code;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    -1
}

/// A running `lbx`.
pub struct Spawned {
    pub child: std::process::Child,
    pid_file: PathBuf,
    code_file: PathBuf,
}

impl Spawned {
    pub fn take_stdout(&mut self) -> std::process::ChildStdout {
        self.child.stdout.take().unwrap()
    }

    pub fn take_stderr(&mut self) -> std::process::ChildStderr {
        self.child.stderr.take().unwrap()
    }

    fn pid(&self) -> String {
        for _ in 0..200 {
            if let Ok(p) = std::fs::read_to_string(&self.pid_file)
                && !p.trim().is_empty()
            {
                return p.trim().to_string();
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("lbx has no pid");
    }

    /// Send `signal` (`INT`, `TERM`) to it.
    pub fn signal(&self, signal: &str) {
        let _ = std::process::Command::new("kill")
            .args([format!("-{signal}"), self.pid()])
            .status();
    }

    /// Wait for it to end and return its exit status.
    pub fn wait_code(&mut self) -> i32 {
        let _ = self.child.wait();
        read_code(&self.code_file)
    }
}
