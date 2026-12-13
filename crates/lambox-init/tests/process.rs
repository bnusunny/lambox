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
fn a_malformed_port_allow_list_stops_the_daemon_with_a_message_not_an_open_tunnel() {
    let output = daemon(&["--", "true"])
        .env("LAMBOX_INIT_TCP_ALLOWED_PORTS", "8081,http")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("LAMBOX_INIT_TCP_ALLOWED_PORTS"), "{stderr}");
}

#[test]
fn version_names_the_protocol() {
    let output = daemon(&["--version"]).output().unwrap();
    assert!(String::from_utf8_lossy(&output.stdout).contains("(protocol 1)"));
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Ask a running daemon's health route, retrying while it starts.
fn health(port: u16) -> String {
    use std::io::{Read, Write};
    for _ in 0..100 {
        if let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", port)) {
            let _ = s.write_all(b"GET /v1/health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
            let mut out = String::new();
            if s.read_to_string(&mut out).is_ok() && out.starts_with("HTTP/1.1 200") {
                return out;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("the daemon on port {port} never answered");
}

/// Stops the child when the test ends, however it ends.
struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_port_in_use_is_refused_with_status_2() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let output = daemon(&["--", "true"])
        .env("LAMBOX_INIT_PORT", port.to_string())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot listen"));
}

#[test]
fn a_sandbox_with_no_app_serves_until_stopped() {
    let port = free_port();
    let child = daemon(&[])
        .env("LAMBOX_INIT_PORT", port.to_string())
        .spawn()
        .unwrap();
    let _running = Running(child);
    let body = health(port);
    assert!(body.contains(r#""state":"waiting""#), "{body}");
    assert!(!body.contains("app_exited"), "{body}");
}

#[test]
fn keep_mode_serves_after_the_app_exits_and_reports_its_status() {
    let port = free_port();
    let child = daemon(&["--", "sh", "-c", "exit 5"])
        .env("LAMBOX_INIT_PORT", port.to_string())
        .env("LAMBOX_INIT_ON_CHILD_EXIT", "keep")
        .spawn()
        .unwrap();
    let _running = Running(child);
    for _ in 0..100 {
        if health(port).contains(r#""app_exited":5"#) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("health never reported the app's exit");
}

#[test]
fn the_helper_arguments_are_checked_before_anything_starts() {
    let status = daemon(&["__session-exec"]).status().unwrap();
    assert_eq!(status.code(), Some(2));
}
