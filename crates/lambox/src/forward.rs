//! A local port forward: listen on this machine's loopback and carry each connection to a port
//! inside the VM through the daemon's tunnel.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

use crate::daemon::Daemon;
use crate::error::{Error, Result};

/// Listens on `127.0.0.1` and carries each connection to a port in the VM. Loopback only: the
/// VM's service becomes reachable by local processes, not by other machines.
///
/// Every local connection opens its own tunnel, so the forward outlives a suspend and resume of
/// the VM. A tunnel does not (`PLATFORM-FINDINGS.md`, T11): connections in flight at the suspend
/// are reset, and the next local connection dials a new tunnel (the platform resumes the VM
/// for it). Dropping the forward stops listening and ends the connections in flight.
pub struct PortForward {
    port: u16,
    remote_port: u16,
    errors: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

impl PortForward {
    /// The local port, which is the one asked for unless that was 0.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The port in the VM.
    pub fn remote_port(&self) -> u16 {
        self.remote_port
    }

    /// Why connections failed so far, one message each.
    pub fn errors(&self) -> Vec<String> {
        self.errors.lock().expect("errors lock").clone()
    }

    /// Stop listening and end the connections in flight.
    pub fn close(self) {}
}

impl Drop for PortForward {
    fn drop(&mut self) {
        // The task owns the connections' tasks, so they end with it.
        self.task.abort();
    }
}

/// Carry one local connection. A failure resets it (RST), so the local client sees the failure
/// rather than a clean, short end.
async fn carry(daemon: Daemon, remote_port: u16, mut conn: TcpStream) -> Result<()> {
    let relayed = match daemon.tcp_open(remote_port).await {
        Ok(tunnel) => {
            let (rx, tx) = conn.split();
            tunnel.relay_io(rx, tx).await.map(|_| ())
        }
        Err(e) => Err(e),
    };
    if relayed.is_err() {
        let _ = conn.set_zero_linger();
    }
    relayed
}

impl Daemon {
    /// Listen on `127.0.0.1:local_port` (0 picks a free port) and forward each connection to
    /// `remote_port` in the VM. Needs a running tokio runtime.
    pub async fn forward(&self, remote_port: u16, local_port: u16) -> Result<PortForward> {
        if remote_port == 0 {
            return Err(Error::Invalid("the VM port cannot be 0".into()));
        }
        let listener = TcpListener::bind(("127.0.0.1", local_port))
            .await
            .map_err(|e| Error::Invalid(format!("cannot listen on 127.0.0.1:{local_port}: {e}")))?;
        let port = listener.local_addr()?.port();
        let errors = Arc::new(Mutex::new(Vec::new()));
        let task = tokio::spawn(serve(listener, self.clone(), remote_port, errors.clone()));
        Ok(PortForward {
            port,
            remote_port,
            errors,
            task,
        })
    }
}

async fn serve(
    listener: TcpListener,
    daemon: Daemon,
    remote_port: u16,
    errors: Arc<Mutex<Vec<String>>>,
) {
    let note = move |message: String| errors.lock().expect("errors lock").push(message);
    // Dropping the set, when this task is aborted, aborts the connections.
    let mut connections: JoinSet<Option<String>> = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((conn, peer)) => {
                    let daemon = daemon.clone();
                    connections.spawn(async move {
                        carry(daemon, remote_port, conn).await.err().map(|e| format!("{peer}: {e}"))
                    });
                }
                Err(e) => {
                    note(format!("accept: {e}"));
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
            Some(done) = connections.join_next() => {
                if let Ok(Some(message)) = done {
                    note(message);
                }
            }
        }
    }
}
