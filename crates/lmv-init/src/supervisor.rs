//! Starting, watching and stopping the app (the image's `CMD`).
//!
//! The app is an ordinary container process: it keeps the image's environment (without the
//! daemon's own settings), gets its own process group, and writes to the daemon's output so
//! the platform's log capture sees it. An exec is different: it starts from an empty
//! environment (protocol draft, section 6).

use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process_group};
use tokio::sync::oneshot;

use crate::config::ENV_PREFIX;
use crate::reaper::{ExitInfo, Reaper};
use crate::state::Shared;

pub struct App {
    pub pid: i32,
    pub exit: oneshot::Receiver<ExitInfo>,
}

/// Start the app, if the image has a `CMD`. `Ok(None)` means a sandbox with no app.
pub fn start_app(shared: &Shared, reaper: &Reaper) -> Result<Option<App>, String> {
    let argv = &shared.config.app_argv;
    let Some(program) = argv.first() else {
        return Ok(None);
    };
    let mut command = Command::new(program);
    command.args(&argv[1..]);
    // The daemon's own settings and nothing else of ours stay out of the app's environment.
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with(ENV_PREFIX) {
            command.env_remove(&name);
        }
    }
    command.stdin(Stdio::null()).process_group(0);

    let child = command
        .spawn()
        .map_err(|e| format!("cannot start {program:?}: {e}"))?;
    let pid = child.id() as i32;
    // Dropping the handle neither kills nor waits: the reaper collects the status.
    drop(child);
    let exit = reaper.register(pid);

    let mut app = shared.app.lock().expect("app lock");
    app.started = true;
    app.pgid = Some(pid);
    Ok(Some(App { pid, exit }))
}

fn signal_group(pgid: i32, signal: Signal) {
    if let Some(pid) = Pid::from_raw(pgid) {
        // A group that is already gone is the goal, not an error.
        let _ = kill_process_group(pid, signal);
    }
}

/// Send TERM to the app's process group.
pub fn terminate_app_group(shared: &Shared) {
    let pgid = shared.app.lock().expect("app lock").pgid;
    if let Some(pgid) = pgid {
        signal_group(pgid, Signal::TERM);
    }
}

/// TERM, then KILL if the app is still there after `grace`.
pub async fn stop_app(shared: &Shared, grace: Duration) {
    let pgid = shared.app.lock().expect("app lock").pgid;
    let Some(pgid) = pgid else { return };
    if shared.app_exit_status().is_some() {
        return;
    }
    signal_group(pgid, Signal::TERM);
    let deadline = tokio::time::Instant::now() + grace;
    while tokio::time::Instant::now() < deadline {
        if shared.app_exit_status().is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    signal_group(pgid, Signal::KILL);
}
