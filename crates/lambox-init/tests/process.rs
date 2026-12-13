//! Runs the real binary as the container's main process.

use std::process::Command;

fn daemon(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lambox-init"));
    command.env("LAMBOX_INIT_PORT", "0").args(args);
    command
}

#[test]
fn the_daemon_exits_with_the_apps_status() {
    let status = daemon(&["--", "sh", "-c", "exit 3"]).status().unwrap();
    assert_eq!(status.code(), Some(3));
}

#[test]
fn a_signal_death_is_reported_as_128_plus_the_signal() {
    let status = daemon(&["--", "sh", "-c", "kill -KILL $$"])
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(137));
}

#[test]
fn a_missing_program_is_127() {
    let status = daemon(&["--", "/no/such/program"]).status().unwrap();
    assert_eq!(status.code(), Some(127));
}

#[test]
fn the_apps_environment_has_no_daemon_settings() {
    let output = daemon(&["--", "sh", "-c", "env"])
        .env("KEEP_ME", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("KEEP_ME=1"));
    assert!(!text.contains("LAMBOX_INIT_"));
}

#[test]
fn a_bad_setting_is_refused_with_status_2() {
    let status = daemon(&["--", "true"])
        .env("LAMBOX_INIT_READY_MODE", "bogus")
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(2));
}

#[test]
fn version_names_the_protocol() {
    let output = daemon(&["--version"]).output().unwrap();
    assert!(String::from_utf8_lossy(&output.stdout).contains("(protocol 1)"));
}
