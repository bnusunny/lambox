//! `lbx port-forward --reconnect`: the listener outlives failed opens, and the forward ends
//! when the VM is gone. Run against a control-plane stand-in and a real daemon in this process.
#![cfg(target_os = "linux")]

mod support;

use std::io::BufRead;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};
use support::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const WAIT: Duration = Duration::from_secs(30);

/// A running `lbx port-forward`, its `--json` stdout read line by line.
struct Forward {
    child: Spawned,
    lines: mpsc::Receiver<Value>,
    port: u16,
}

impl Forward {
    async fn start(cp: &Stub, flags: &[&str], remote: u16) -> Forward {
        let spec = format!("0:{remote}");
        let mut args = vec!["--json", "port-forward"];
        args.extend(flags);
        args.extend(["m-1", &spec]);
        let mut child = lbx(cp, &args).spawn();
        let stdout = child.take_stdout();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for l in std::io::BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
            {
                if let Ok(v) = serde_json::from_str(&l) {
                    let _ = tx.send(v);
                }
            }
        });
        let mut f = Forward {
            child,
            lines,
            port: 0,
        };
        let listening = f.next();
        assert_eq!(listening["event"], "listening", "{listening}");
        f.port = listening["port"].as_u64().unwrap() as u16;
        f
    }

    /// The next stdout event, within a deadline so a forward that does not act fails the test
    /// instead of hanging it.
    fn next(&self) -> Value {
        self.lines
            .recv_timeout(WAIT)
            .expect("lbx printed no further event")
    }

    /// Whether no further event arrives soon.
    fn quiet(&self) -> bool {
        self.lines.recv_timeout(Duration::from_millis(700)).is_err()
    }

    /// One connection that carries `text` to the guest service and back; `Err` when the
    /// forward reset or closed it.
    async fn round_trip(&self, text: &str) -> std::io::Result<String> {
        let mut c = TcpStream::connect(("127.0.0.1", self.port)).await?;
        c.write_all(text.as_bytes()).await?;
        let mut got = vec![0u8; text.len()];
        tokio::time::timeout(WAIT, c.read_exact(&mut got))
            .await
            .map_err(|_| std::io::Error::other("no answer"))??;
        Ok(String::from_utf8(got).unwrap())
    }

    /// The exit status, within a deadline.
    fn exit_code(mut self) -> i32 {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(self.child.wait_code());
        });
        rx.recv_timeout(WAIT).expect("lbx did not exit")
    }
}

/// A port nothing listens on yet, in the VM (this process).
async fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    l.local_addr().unwrap().port()
}

/// Upper-cases what it reads, on `port`.
async fn serve_upper(port: u16) -> tokio::task::JoinHandle<()> {
    let l = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 64];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 || s.write_all(&buf[..n].to_ascii_uppercase()).await.is_err() {
                        break;
                    }
                }
            });
        }
    })
}

async fn terminate(cp: &Stub) {
    assert_eq!(lbx(cp, &["terminate", "m-1"]).run().await.code, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_listener_survives_a_failed_open_and_serves_the_next_connection() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let guest = free_port().await;
    let fwd = Forward::start(&cp, &["--reconnect"], guest).await;

    assert!(fwd.round_trip("a").await.is_err(), "nothing listens yet");
    let e = fwd.next();
    assert_eq!(
        (e["event"].clone(), e["state"].clone(), e["attempt"].clone()),
        (json!("reconnecting"), json!("RUNNING"), json!(1)),
        "{e}"
    );
    assert!(fwd.round_trip("b").await.is_err());
    assert_eq!(fwd.next()["attempt"], 2);

    let service = serve_upper(guest).await;
    assert_eq!(
        fwd.round_trip("c").await.unwrap(),
        "C",
        "same port, now served"
    );
    let e = fwd.next();
    assert_eq!(
        (e["event"].clone(), e["after"].clone()),
        (json!("reconnected"), json!(2))
    );
    // The count starts again after a success.
    service.abort();
    let _ = service.await;
    assert!(fwd.round_trip("d").await.is_err());
    assert_eq!(fwd.next()["attempt"], 1);

    fwd.child.signal("TERM");
    assert_eq!(
        fwd.next(),
        json!({"event": "stopped", "microvmId": "m-1", "reason": "signal"})
    );
    assert_eq!(fwd.exit_code(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_terminated_vm_ends_the_forward_with_the_not_found_status() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let guest = free_port().await;
    let mut fwd = Forward::start(&cp, &["--reconnect"], guest).await;
    let stderr = fwd.child.take_stderr();

    terminate(&cp).await;
    assert!(fwd.round_trip("a").await.is_err());
    let e = fwd.next();
    assert_eq!(
        e,
        json!({"event": "stopped", "microvmId": "m-1", "reason": "gone"})
    );
    assert_eq!(fwd.exit_code(), 6);
    let mut text = String::new();
    let _ = std::io::Read::read_to_string(&mut { stderr }, &mut text);
    let last: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    assert_eq!(
        (last["code"].clone(), last["exitCode"].clone()),
        (json!("E_NOT_FOUND"), json!(6))
    );
    assert!(
        last["message"].as_str().unwrap().contains("terminated"),
        "{last}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_the_control_plane_no_longer_knows_ends_the_forward() {
    let vm = fake_vm::start(None).await;
    let gone = Arc::new(AtomicBool::new(false));
    let flag = gone.clone();
    let endpoint = vm.endpoint();
    let cp = Stub::start(move |req| {
        if req.path.ends_with("/auth-token") {
            Resp::ok(json!({"authToken": {"X-aws-proxy-auth": "tok"}}))
        } else if flag.load(Ordering::SeqCst) {
            Resp::error(404, "ResourceNotFoundException", "m-1 is gone")
        } else {
            Resp::ok(vm_json(&endpoint))
        }
    });
    let guest = free_port().await;
    let fwd = Forward::start(&cp, &["--reconnect"], guest).await;
    gone.store(true, Ordering::SeqCst);
    assert!(fwd.round_trip("a").await.is_err());
    assert_eq!(fwd.next()["reason"], "gone");
    assert_eq!(fwd.exit_code(), 6);
}

fn vm_json(endpoint: &str) -> Value {
    support::vm("m-1", "RUNNING", endpoint)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_suspended_vm_keeps_the_forward_running() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let guest = free_port().await;
    let fwd = Forward::start(&cp, &["--reconnect"], guest).await;
    assert_eq!(lbx(&cp, &["suspend", "m-1"]).run().await.code, 0);
    assert!(fwd.round_trip("a").await.is_err());
    let e = fwd.next();
    assert_eq!(
        (e["event"].clone(), e["state"].clone()),
        (json!("reconnecting"), json!("SUSPENDED"))
    );
    // The process is still there, on the same port, and serves once the VM answers.
    assert_eq!(lbx(&cp, &["resume", "m-1"]).run().await.code, 0);
    let _service = serve_upper(guest).await;
    assert_eq!(fwd.round_trip("b").await.unwrap(), "B");
    fwd.child.signal("TERM");
    assert_eq!(fwd.exit_code(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_reconnect_nothing_changes() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let guest = free_port().await;
    let fwd = Forward::start(&cp, &[], guest).await;
    terminate(&cp).await;
    assert!(fwd.round_trip("a").await.is_err());
    assert!(
        fwd.quiet(),
        "no reconnecting or stopped event without the flag"
    );
    // Still listening: it never looks at the VM's state.
    assert!(fwd.round_trip("b").await.is_err());
    fwd.child.signal("TERM");
    let code = fwd.exit_code();
    assert_eq!(code, 0);
}
