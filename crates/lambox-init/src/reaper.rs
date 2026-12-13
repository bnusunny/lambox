//! Collecting the exit status of every child.
//!
//! The daemon is the container's main process (PID 1 in the VM, measured in
//! `PLATFORM-FINDINGS.md`, T8), so orphaned processes reparent to it and nobody else reaps
//! them. One thread calls `wait` (pid -1: any child in any process group), so a child's
//! status is never stolen by a second waiter. `waitpid(None)` would be pid 0, the daemon's
//! own process group, and would miss the app and every exec, which run in their own groups.
//!
//! Because `wait(-1)` takes every child of the process, there is exactly one reaper per
//! process ([`Reaper::global`]). Code that starts a child registers its pid here and waits on
//! the returned channel instead of calling `wait` itself.

use std::collections::HashMap;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;

use rustix::io::Errno;
use rustix::process::{WaitOptions, wait};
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
    /// Children that ended before anyone registered for them. Orphans that reparented to the
    /// daemon also land here; the map is cleared of entries nobody will claim when it grows.
    early: HashMap<i32, ExitInfo>,
}

/// Unclaimed statuses kept at most. Past this, the oldest are irrelevant orphans.
const EARLY_MAX: usize = 4096;

#[derive(Default)]
pub struct Reaper {
    inner: Mutex<Inner>,
    /// Woken by `register`, so the thread can block while the daemon has no children.
    has_children: Condvar,
}

impl Reaper {
    /// The process's reaper. The first call starts its thread.
    pub fn global() -> &'static Reaper {
        static REAPER: OnceLock<&'static Reaper> = OnceLock::new();
        REAPER.get_or_init(|| {
            let reaper: &'static Reaper = Box::leak(Box::default());
            std::thread::Builder::new()
                .name("lambox-init-reaper".into())
                .spawn(move || reaper.run())
                .expect("start the reaper thread");
            reaper
        })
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
        drop(inner);
        self.has_children.notify_all();
        rx
    }

    fn deliver(&self, pid: i32, info: ExitInfo) {
        let mut inner = self.inner.lock().expect("reaper lock");
        match inner.waiters.remove(&pid) {
            Some(tx) => {
                let _ = tx.send(info);
            }
            None => {
                if inner.early.len() >= EARLY_MAX {
                    inner.early.clear();
                }
                inner.early.insert(pid, info);
            }
        }
    }

    fn run(&self) {
        loop {
            match wait(WaitOptions::empty()) {
                Ok(Some((pid, status))) => {
                    let info = ExitInfo {
                        code: status.exit_status(),
                        signal: status.terminating_signal(),
                    };
                    self.deliver(pid.as_raw_nonzero().get(), info);
                }
                Ok(None) | Err(Errno::INTR) => {}
                // No children right now. Sleep until a registration or a second passes (a
                // child can be spawned and end before it is registered).
                Err(_) => {
                    let inner = self.inner.lock().expect("reaper lock");
                    let _ = self
                        .has_children
                        .wait_timeout(inner, Duration::from_secs(1));
                }
            }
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
        reaper.deliver(
            42,
            ExitInfo {
                code: Some(7),
                signal: None,
            },
        );
        let mut rx = reaper.register(42);
        assert_eq!(rx.try_recv().unwrap().code, Some(7));
    }

    #[test]
    fn a_registered_waiter_gets_the_status_when_it_arrives() {
        let reaper = Reaper::default();
        let mut rx = reaper.register(43);
        assert!(rx.try_recv().is_err());
        reaper.deliver(
            43,
            ExitInfo {
                code: None,
                signal: Some(15),
            },
        );
        assert_eq!(rx.try_recv().unwrap().signal, Some(15));
    }
}
