//! Collecting the exit status of every child.
//!
//! The daemon is the container's main process (PID 1 in the VM, measured in
//! `PLATFORM-FINDINGS.md`, T8), so orphaned processes reparent to it and nobody else reaps
//! them. One loop calls `wait` (pid -1, any child in any process group), so a child's status is never stolen by a
//! second waiter. Code that starts a child registers its pid here and waits on the returned
//! channel instead of calling `wait` itself.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustix::process::{WaitOptions, wait};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::oneshot;

/// How a child ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitInfo {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

impl ExitInfo {
    /// The status a shell would report: the code, or 128 plus the signal.
    pub fn shell_status(&self) -> i32 {
        match (self.code, self.signal) {
            (Some(code), _) => code,
            (None, Some(signal)) => 128 + signal,
            (None, None) => 1,
        }
    }
}

#[derive(Default)]
struct Inner {
    waiters: HashMap<i32, oneshot::Sender<ExitInfo>>,
    /// Children that ended before anyone registered for them.
    early: HashMap<i32, ExitInfo>,
}

#[derive(Default)]
pub struct Reaper {
    inner: Mutex<Inner>,
}

impl Reaper {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Ask to be told when `pid` ends. Safe to call after the child has already ended.
    pub fn register(&self, pid: i32) -> oneshot::Receiver<ExitInfo> {
        let (tx, rx) = oneshot::channel();
        let mut inner = self.inner.lock().expect("reaper lock");
        match inner.early.remove(&pid) {
            Some(info) => {
                let _ = tx.send(info);
            }
            None => {
                inner.waiters.insert(pid, tx);
            }
        }
        rx
    }

    /// Reap every child that has ended. Returns how many.
    pub fn reap_ready(&self) -> usize {
        let mut reaped = 0;
        while let Ok(Some((pid, status))) = wait(WaitOptions::NOHANG) {
            reaped += 1;
            let info = ExitInfo {
                code: status.exit_status(),
                signal: status.terminating_signal(),
            };
            let raw = pid.as_raw_nonzero().get();
            let mut inner = self.inner.lock().expect("reaper lock");
            match inner.waiters.remove(&raw) {
                Some(tx) => {
                    let _ = tx.send(info);
                }
                None => {
                    inner.early.insert(raw, info);
                }
            }
        }
        reaped
    }

    /// Reap on every SIGCHLD, and once a second in case a signal was coalesced.
    pub async fn run(self: Arc<Self>) {
        let Ok(mut sigchld) = signal(SignalKind::child()) else {
            eprintln!("lmv-init: cannot watch for SIGCHLD; polling instead");
            loop {
                self.reap_ready();
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        };
        loop {
            tokio::select! {
                _ = sigchld.recv() => {}
                () = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            self.reap_ready();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shell_status_is_the_code_or_128_plus_the_signal() {
        assert_eq!(
            ExitInfo {
                code: Some(3),
                signal: None
            }
            .shell_status(),
            3
        );
        assert_eq!(
            ExitInfo {
                code: None,
                signal: Some(9)
            }
            .shell_status(),
            137
        );
        assert_eq!(
            ExitInfo {
                code: None,
                signal: None
            }
            .shell_status(),
            1
        );
    }

    #[test]
    fn registering_after_the_child_ended_still_delivers_the_status() {
        let reaper = Reaper::default();
        reaper.inner.lock().unwrap().early.insert(
            42,
            ExitInfo {
                code: Some(7),
                signal: None,
            },
        );
        let mut rx = reaper.register(42);
        assert_eq!(rx.try_recv().unwrap().code, Some(7));
    }
}
