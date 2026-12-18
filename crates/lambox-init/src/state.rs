//! Shared state: the per-VM bootstrap, the lifecycle flags and what the supervisor learned
//! about the app. Nothing here is created per VM before `/run`: the process state is part of
//! the image snapshot, so every VM restored from it starts with exactly this (see
//! `docs/design/PLATFORM-FINDINGS.md`, "Clone safety").

use std::sync::Mutex;

use tokio::sync::Mutex as AsyncMutex;

use crate::config::Config;

/// A failure of the app's `/run` hook, kept so a replay returns the same answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFailure {
    pub status: u16,
    pub message: String,
}

#[derive(Debug, Default)]
pub struct Boot {
    /// The first `/run` arrived. Later ones replay its result.
    pub started: bool,
    pub microvm_id: Option<String>,
    /// The first `/run` finished and the app's hook, if any, accepted it.
    pub ready: bool,
    pub failed: Option<RunFailure>,
}

#[derive(Debug, Default)]
pub struct Lifecycle {
    pub suspended: bool,
    /// A `/resume` hook ran since start. Reported in health so clients revalidate.
    pub resumed: bool,
    pub terminating: bool,
}

#[derive(Debug, Default)]
pub struct AppStatus {
    pub started: bool,
    /// The app's process group, which is also its pid.
    pub pgid: Option<i32>,
    /// Exit status of the app: the code, or 128 plus the signal.
    pub exited: Option<i32>,
}

pub struct Shared {
    pub config: Config,
    pub boot: Mutex<Boot>,
    /// Serializes `/run`, so a replay waits for the first call's result.
    pub run_gate: AsyncMutex<()>,
    pub lifecycle: Mutex<Lifecycle>,
    pub app: Mutex<AppStatus>,
    pub execs: crate::exec::Registry,
    /// TCP tunnels open now.
    pub tunnels: std::sync::atomic::AtomicUsize,
    pub sessions: crate::sessions::Sessions,
    pub home: crate::home::Home,
}

impl Shared {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            boot: Mutex::new(Boot::default()),
            run_gate: AsyncMutex::new(()),
            lifecycle: Mutex::new(Lifecycle::default()),
            app: Mutex::new(AppStatus::default()),
            execs: crate::exec::Registry::new(),
            tunnels: std::sync::atomic::AtomicUsize::new(0),
            sessions: crate::sessions::Sessions::default(),
            home: crate::home::Home::default(),
        }
    }

    pub fn is_ready(&self) -> bool {
        self.boot.lock().expect("boot lock").ready
    }

    pub fn app_exit_status(&self) -> Option<i32> {
        self.app.lock().expect("app lock").exited
    }
}
