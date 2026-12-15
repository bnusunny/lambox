//! `lbx port-forward`: listen on this machine's loopback and carry each connection to a port
//! inside the VM through the daemon's tunnel. The listener binds `127.0.0.1` only: the VM's
//! service becomes reachable by local processes, not by other machines.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use lambox::error::AwsKind;
use lambox::{Daemon, Error, Microvms, Result};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// `[LOCAL:]REMOTE`; a missing LOCAL means the same number as REMOTE.
pub fn parse(spec: &str) -> Result<(u16, u16)> {
    let port = |s: &str| {
        s.parse::<u16>()
            .map_err(|_| Error::Usage(format!("{s:?} is not a port")))
    };
    match spec.split_once(':') {
        Some((local, remote)) => Ok((port(local)?, port(remote).and_then(nonzero)?)),
        None => {
            let p = port(spec).and_then(nonzero)?;
            Ok((p, p))
        }
    }
}

fn nonzero(p: u16) -> Result<u16> {
    if p == 0 {
        Err(Error::Usage("the VM port cannot be 0".into()))
    } else {
        Ok(p)
    }
}

/// What `--reconnect` adds: the control plane, to tell a VM that is gone from one that is
/// suspended or slow, and the count of opens that failed since one last worked.
pub struct Reconnect {
    pub control: Microvms,
    failures: AtomicU32,
    gone: mpsc::UnboundedSender<Error>,
}

impl Reconnect {
    pub fn new(control: Microvms) -> (Arc<Self>, mpsc::UnboundedReceiver<Error>) {
        let (gone, rx) = mpsc::unbounded_channel();
        let this = Self {
            control,
            failures: AtomicU32::new(0),
            gone,
        };
        (Arc::new(this), rx)
    }

    /// A connection failed after its own bounded retry. Ends the forward when the VM is gone;
    /// otherwise says so, and the next connection tries again.
    async fn failed(&self, id: &str, json: bool, e: &Error) {
        let attempt = self.failures.fetch_add(1, Ordering::SeqCst) + 1;
        let state = match self.control.get(id).await {
            Ok(info) => {
                if is_gone(&info.state) {
                    let why = info
                        .state_reason
                        .unwrap_or_else(|| "no reason given".into());
                    let _ = self.gone.send(Error::NotFound(format!(
                        "{id} is {}: {why}",
                        info.state.to_lowercase()
                    )));
                    return;
                }
                Some(info.state)
            }
            Err(Error::Aws {
                kind: AwsKind::NotFound,
                message,
            }) => {
                let _ = self.gone.send(Error::NotFound(message));
                return;
            }
            // Any other failure to ask (credentials, throttling) says nothing about the VM.
            Err(_) => None,
        };
        eprintln!("lbx: reconnecting (attempt {attempt}): {e}");
        if json {
            println!("{}", reconnecting(id, state.as_deref(), attempt, e));
        }
    }

    fn opened(&self, id: &str, json: bool) {
        let after = self.failures.swap(0, Ordering::SeqCst);
        if after > 0 {
            eprintln!("lbx: reconnected after {after} failed attempt(s)");
            if json {
                println!("{}", reconnected(id, after));
            }
        }
    }
}

/// A VM in one of these states does not come back.
fn is_gone(state: &str) -> bool {
    matches!(state, "TERMINATED" | "TERMINATING")
}

pub async fn run(
    daemon: Daemon,
    id: &str,
    local: u16,
    remote: u16,
    json: bool,
    reconnect: Option<(Arc<Reconnect>, mpsc::UnboundedReceiver<Error>)>,
) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", local))
        .await
        .map_err(|e| Error::Invalid(format!("cannot listen on 127.0.0.1:{local}: {e}")))?;
    let bound = listener.local_addr()?;
    eprintln!("Forwarding {bound} -> 127.0.0.1:{remote} in the VM. Ctrl-C stops.");
    if json {
        println!("{}", listening(id, bound, remote));
    }
    let (reconnect, mut gone) = match reconnect {
        Some((r, rx)) => (Some(r), Some(rx)),
        None => (None, None),
    };
    let finish = |reason: &str| {
        if reconnect.is_some() && json {
            println!("{}", stopped(id, reason));
        }
    };
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (mut conn, peer) = accepted?;
                let daemon = daemon.clone();
                let reconnect = reconnect.clone();
                let id = id.to_string();
                // Each connection opens its own tunnel, so the forward outlives a suspend of the
                // VM. A connection that fails is reset, so the client sees the failure and not a
                // clean, short end.
                tokio::spawn(async move {
                    let failure = match daemon.tcp_open(remote).await {
                        Ok(tunnel) => {
                            if let Some(r) = &reconnect {
                                r.opened(&id, json);
                            }
                            let (rx, tx) = conn.split();
                            match tunnel.relay_io(rx, tx).await {
                                Ok(_) => None,
                                Err(e) => {
                                    eprintln!("lbx: {peer}: {e}");
                                    Some(e)
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!("lbx: {peer}: cannot reach port {remote} in the VM: {e}");
                            Some(e)
                        }
                    };
                    if let Some(e) = failure {
                        let _ = conn.set_zero_linger();
                        if let Some(r) = &reconnect {
                            r.failed(&id, json, &e).await;
                        }
                    }
                });
            }
            Some(e) = recv(&mut gone) => {
                finish("gone");
                return Err(e);
            }
            _ = tokio::signal::ctrl_c() => { finish("signal"); return Ok(()) }
            () = crate::signals::terminate() => { finish("signal"); return Ok(()) }
        }
    }
}

/// The next message, or never when there is no channel (`--reconnect` is off).
async fn recv(rx: &mut Option<mpsc::UnboundedReceiver<Error>>) -> Option<Error> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

fn reconnecting(id: &str, state: Option<&str>, attempt: u32, e: &Error) -> serde_json::Value {
    serde_json::json!({
        "event": "reconnecting", "microvmId": id, "state": state,
        "attempt": attempt, "message": e.to_string(),
    })
}

fn reconnected(id: &str, after: u32) -> serde_json::Value {
    serde_json::json!({"event": "reconnected", "microvmId": id, "after": after})
}

fn stopped(id: &str, reason: &str) -> serde_json::Value {
    serde_json::json!({"event": "stopped", "microvmId": id, "reason": reason})
}

/// The first `--json` line: the address to connect to (with `LOCAL` 0, the port chosen).
fn listening(id: &str, bound: std::net::SocketAddr, remote: u16) -> serde_json::Value {
    serde_json::json!({
        "event": "listening",
        "microvmId": id,
        "local": bound.to_string(),
        "port": bound.port(),
        "remote": remote,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_listening_line_names_the_port_that_was_chosen() {
        let line = listening("m-1", "127.0.0.1:40123".parse().unwrap(), 5432);
        assert_eq!(
            line,
            serde_json::json!({"event": "listening", "microvmId": "m-1",
                "local": "127.0.0.1:40123", "port": 40123, "remote": 5432})
        );
    }

    #[test]
    fn only_a_terminating_or_terminated_vm_is_gone() {
        assert!(is_gone("TERMINATED") && is_gone("TERMINATING"));
        for s in ["RUNNING", "SUSPENDED", "SUSPENDING", "PENDING"] {
            assert!(!is_gone(s), "{s}");
        }
    }

    #[test]
    fn the_reconnect_events_have_a_fixed_shape() {
        let e = Error::Transport("x".into());
        assert_eq!(
            reconnecting("m-1", Some("SUSPENDED"), 2, &e),
            serde_json::json!({"event": "reconnecting", "microvmId": "m-1",
                "state": "SUSPENDED", "attempt": 2, "message": "connection failed: x"})
        );
        assert_eq!(
            reconnecting("m-1", None, 1, &e)["state"],
            serde_json::Value::Null
        );
        assert_eq!(
            reconnected("m-1", 3),
            serde_json::json!({"event": "reconnected", "microvmId": "m-1", "after": 3})
        );
        assert_eq!(
            stopped("m-1", "gone"),
            serde_json::json!({"event": "stopped", "microvmId": "m-1", "reason": "gone"})
        );
    }

    #[test]
    fn specs_name_a_local_and_a_remote_port() {
        assert_eq!(parse("8080").unwrap(), (8080, 8080));
        assert_eq!(parse("0:5432").unwrap(), (0, 5432));
        assert_eq!(parse("15432:5432").unwrap(), (15432, 5432));
        assert!(parse("5432:0").is_err());
        assert!(parse("x:1").is_err());
        assert!(parse("70000").is_err());
    }
}
