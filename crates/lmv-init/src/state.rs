//! Shared state: the per-VM bootstrap, the lifecycle flags and what the supervisor learned
//! about the app. Nothing here is created per VM before `/run`: the process state is part of
//! the image snapshot, so every VM restored from it starts with exactly this (see
//! `docs/design/PLATFORM-FINDINGS.md`, "Clone safety").

use std::sync::Mutex;

use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;

use crate::config::Config;

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Compare two strings in time that does not depend on where they differ. Their lengths are
/// not secret (both are hex digests of the same length).
pub fn ct_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// A failure of the app's `/run` hook, kept so a replay returns the same answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFailure {
    pub status: u16,
    pub message: String,
}

#[derive(Debug, Default)]
pub struct Boot {
    /// SHA-256 of the daemon bearer token, set by the first valid `/run`.
    pub token_sha256: Option<String>,
    pub microvm_id: Option<String>,
    /// The first `/run` finished and the app's hook, if any, accepted it.
    pub ready: bool,
    pub failed: Option<RunFailure>,
    /// Running execs allowed, from the bootstrap envelope's limits.
    pub exec_max: Option<u32>,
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
        }
    }

    pub fn is_ready(&self) -> bool {
        self.boot.lock().expect("boot lock").ready
    }

    pub fn app_exit_status(&self) -> Option<i32> {
        self.app.lock().expect("app lock").exited
    }

    /// Check a presented bearer token against the stored hash.
    pub fn check_token(&self, presented: &str) -> TokenCheck {
        match &self.boot.lock().expect("boot lock").token_sha256 {
            None => TokenCheck::NotBootstrapped,
            Some(stored) if ct_eq(stored, &sha256_hex(presented.as_bytes())) => TokenCheck::Valid,
            Some(_) => TokenCheck::Invalid,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenCheck {
    /// No `/run` has installed a token yet: answer 503.
    NotBootstrapped,
    Valid,
    /// Answer 401.
    Invalid,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_a_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn constant_time_equality_needs_equal_length_and_content() {
        assert!(ct_eq("abc", "abc"));
        assert!(!ct_eq("abc", "abd"));
        assert!(!ct_eq("abc", "abcd"));
        assert!(ct_eq("", ""));
    }

    #[test]
    fn tokens_are_refused_before_bootstrap_and_checked_by_hash_after() {
        let shared = Shared::new(Config::default());
        assert_eq!(shared.check_token("anything"), TokenCheck::NotBootstrapped);
        shared.boot.lock().unwrap().token_sha256 = Some(sha256_hex(b"s3cret"));
        assert_eq!(shared.check_token("s3cret"), TokenCheck::Valid);
        assert_eq!(shared.check_token("S3cret"), TokenCheck::Invalid);
        assert_eq!(shared.check_token(""), TokenCheck::Invalid);
    }
}
