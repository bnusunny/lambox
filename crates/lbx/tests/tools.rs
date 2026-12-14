//! `lbx cp`, `port-forward`, `tcp-pipe` and the ssh commands, against a daemon in this
//! process. The ssh commands run `ssh` and `ssh-keygen` from a directory of stand-ins, and
//! the VM-side setup script is replaced by one that prints a fixed host key.
#![cfg(target_os = "linux")]

mod support;

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use support::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

// ------------------------------------------------------------------------------- cp

#[tokio::test(flavor = "multi_thread")]
async fn cp_copies_a_file_and_a_directory_both_ways() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let local = scratch("cp-local");
    let remote = scratch("cp-remote");
    std::fs::write(local.join("a.txt"), "alpha").unwrap();
    std::fs::create_dir_all(local.join("tree/sub")).unwrap();
    std::fs::write(local.join("tree/sub/b.txt"), "beta").unwrap();

    let file_to = format!("m-1:{}/a.txt", remote.display());
    let out = lbx(
        &cp,
        &["cp", &local.join("a.txt").display().to_string(), &file_to],
    )
    .run()
    .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(
        std::fs::read_to_string(remote.join("a.txt")).unwrap(),
        "alpha"
    );

    let dir_to = format!("m-1:{}/", remote.display());
    let out = lbx(
        &cp,
        &["cp", &local.join("tree").display().to_string(), &dir_to],
    )
    .run()
    .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(
        std::fs::read_to_string(remote.join("tree/sub/b.txt")).unwrap(),
        "beta"
    );

    let back = scratch("cp-back");
    let from = format!("m-1:{}/tree", remote.display());
    let out = lbx(
        &cp,
        &["cp", &from, &back.join("tree").display().to_string()],
    )
    .run()
    .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(
        std::fs::read_to_string(back.join("tree/sub/b.txt")).unwrap(),
        "beta"
    );

    let from = format!("m-1:{}/a.txt", remote.display());
    let out = lbx(
        &cp,
        &["cp", &from, &back.join("a.txt").display().to_string()],
    )
    .run()
    .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(
        std::fs::read_to_string(back.join("a.txt")).unwrap(),
        "alpha"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cp_with_parents_creates_the_missing_directories() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let local = scratch("cp-parents");
    let remote = scratch("cp-parents-remote");
    std::fs::write(local.join("f"), "x").unwrap();
    let to = format!("m-1:{}/new/deeper/f", remote.display());
    let src = local.join("f").display().to_string();
    let out = lbx(&cp, &["cp", &src, &to]).run().await;
    assert_eq!(out.code, 6, "a missing parent is not found: {}", out.stdout);
    let out = lbx(&cp, &["cp", "-p", &src, &to]).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(
        std::fs::read_to_string(remote.join("new/deeper/f")).unwrap(),
        "x"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cp_needs_one_remote_side() {
    let cp = control_plane("http://127.0.0.1:1".into());
    let out = lbx(&cp, &["cp", "a", "b"]).run().await;
    assert_eq!(out.code, 2);
    assert!(
        out.stderr.contains("one side of cp must be ID:/path"),
        "{}",
        out.stderr
    );
}

// ----------------------------------------------------------------------- port-forward

/// A TCP echo server in this process; its port.
async fn echo_server() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = [0u8; 256];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    port
}

/// The local port `lbx port-forward` reports on stderr.
fn forwarded_port(stderr: &mut std::io::BufReader<std::process::ChildStderr>) -> u16 {
    let mut line = String::new();
    std::io::BufRead::read_line(stderr, &mut line).unwrap();
    let rest = line.strip_prefix("Forwarding 127.0.0.1:").expect(&line);
    rest.split_whitespace().next().unwrap().parse().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn port_forward_carries_connections_until_it_is_stopped() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let echo = echo_server().await;
    for stop in ["TERM", "INT"] {
        let mut child = lbx(&cp, &["port-forward", "m-1", &format!("0:{echo}")]).spawn();
        let mut stderr = std::io::BufReader::new(child.take_stderr());
        let port = tokio::task::block_in_place(|| forwarded_port(&mut stderr));
        let mut conn = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        conn.write_all(b"ping").await.unwrap();
        let mut got = [0u8; 4];
        conn.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"ping");
        drop(conn);
        child.signal(stop);
        assert_eq!(
            tokio::task::block_in_place(|| child.wait_code()),
            0,
            "{stop}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn port_forward_reports_a_guest_port_nothing_listens_on() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let unused = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut child = lbx(&cp, &["port-forward", "m-1", &format!("0:{unused}")]).spawn();
    let mut stderr = std::io::BufReader::new(child.take_stderr());
    let port = tokio::task::block_in_place(|| forwarded_port(&mut stderr));
    let mut conn = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let mut buf = [0u8; 8];
    let n = conn.read(&mut buf).await.unwrap_or(0);
    assert_eq!(n, 0);
    let mut line = String::new();
    tokio::task::block_in_place(|| std::io::BufRead::read_line(&mut stderr, &mut line).unwrap());
    assert!(
        line.contains(&format!("cannot reach port {unused} in the VM")),
        "{line}"
    );
    child.signal("TERM");
    tokio::task::block_in_place(|| child.wait_code());
}

#[tokio::test(flavor = "multi_thread")]
async fn port_forward_refuses_bad_ports_and_a_busy_local_port() {
    let cp = control_plane("http://127.0.0.1:1".into());
    let out = lbx(&cp, &["port-forward", "m-1", "x"]).run().await;
    assert!(out.stderr.contains("\"x\" is not a port"), "{}", out.stderr);
    let out = lbx(&cp, &["port-forward", "m-1", "0"]).run().await;
    assert!(
        out.stderr.contains("the VM port cannot be 0"),
        "{}",
        out.stderr
    );
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = busy.local_addr().unwrap().port();
    let out = lbx(&cp, &["port-forward", "m-1", &format!("{port}:80")])
        .run()
        .await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("cannot listen on 127.0.0.1"),
        "{}",
        out.stderr
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_pipe_connects_stdin_and_stdout_to_a_guest_port() {
    let vm = fake_vm::start(None).await;
    let cp = control_plane(vm.endpoint());
    let echo = echo_server().await;
    let out = lbx(&cp, &["tcp-pipe", "m-1", &echo.to_string()])
        .stdin(b"through the tunnel")
        .run()
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.stdout, "through the tunnel");
}

// ------------------------------------------------------------------------------- ssh

const HOST_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFAKEHOSTKEY lambox-host";

/// A directory with an `ssh` that records its arguments and exits 7, and an `ssh-keygen`
/// that writes a fixed key pair.
fn fake_tools() -> (std::path::PathBuf, String) {
    let dir = scratch("ssh-tools");
    let record = dir.join("ssh-args");
    let write = |name: &str, body: String| {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    write(
        "ssh",
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nexit 7\n",
            record.display()
        ),
    );
    write(
        "ssh-keygen",
        "#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = -f ] && f=$2; shift; done\n\
         echo private > \"$f\"\necho 'ssh-ed25519 AAAAFAKEUSERKEY lambox-fake' > \"$f.pub\"\n"
            .to_string(),
    );
    let path = format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    (dir, path)
}

/// Agent mode with a script that stands in for the VM's sshd setup.
async fn ssh_vm() -> fake_vm::Vm {
    fake_vm::start(Some(Arc::new(|argv: &[String]| {
        let script = argv.get(2)?;
        if script.contains("sshd_config") {
            Some(format!(
                "echo '{HOST_KEY}'; echo 'lbx: installing openssh-server in the VM' >&2"
            ))
        } else if script.contains("keys/$1") {
            Some("exit 0".into())
        } else {
            None
        }
    })))
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn ssh_sets_up_the_vm_runs_ssh_and_removes_the_key() {
    let vm = ssh_vm().await;
    let cp = control_plane(vm.endpoint());
    let (_dir, path) = fake_tools();
    let out = lbx(
        &cp,
        &["ssh", "m-1", "-u", "dev", "--port", "2200", "--", "uptime"],
    )
    .env("PATH", &path)
    .run()
    .await;
    assert_eq!(out.code, 7, "{}", out.stderr);
    assert!(
        out.stderr.contains("installing openssh-server"),
        "{}",
        out.stderr
    );
    let execs = vm.execs();
    assert_eq!(execs.len(), 2, "{execs:?}");
    // The setup got the user, the port and a key; the removal got the user and the key.
    assert_eq!(execs[0]["argv"][4], "dev");
    assert_eq!(execs[0]["argv"][5], "2200");
    assert!(
        execs[0]["argv"][6]
            .as_str()
            .unwrap()
            .starts_with("ssh-ed25519 AAAAFAKEUSERKEY")
    );
    assert_eq!(execs[1]["argv"][4], "dev");
}

#[tokio::test(flavor = "multi_thread")]
async fn ssh_passes_the_pinned_host_key_and_the_tunnel_to_ssh() {
    let vm = ssh_vm().await;
    let cp = control_plane(vm.endpoint());
    let (dir, path) = fake_tools();
    lbx(&cp, &["ssh", "m-1", "--", "-v"])
        .env("PATH", &path)
        .run()
        .await;
    let args = std::fs::read_to_string(dir.join("ssh-args")).unwrap();
    assert!(args.contains("StrictHostKeyChecking=yes"), "{args}");
    assert!(args.contains("HostKeyAlias=lambox-m-1"), "{args}");
    assert!(args.contains("tcp-pipe m-1 2222"), "{args}");
    assert!(args.lines().last() == Some("-v"), "{args}");
    drop(vm);
}

#[tokio::test(flavor = "multi_thread")]
async fn ssh_reports_a_failed_setup_and_missing_tools_and_bad_names() {
    let vm = fake_vm::start(Some(Arc::new(|argv: &[String]| {
        argv.get(2)
            .filter(|s| s.contains("sshd_config"))
            .map(|_| "echo 'no sshd' >&2; exit 3".to_string())
    })))
    .await;
    let cp = control_plane(vm.endpoint());
    let (_dir, path) = fake_tools();
    let out = lbx(&cp, &["ssh", "m-1"]).env("PATH", &path).run().await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr
            .contains("setting up sshd in the VM failed (3): no sshd"),
        "{}",
        out.stderr
    );
    let out = lbx(&cp, &["ssh", "m-1", "-u", "Bad User"])
        .env("PATH", &path)
        .run()
        .await;
    assert!(out.stderr.contains("is not a user name"), "{}", out.stderr);
    let out = lbx(&cp, &["ssh", "m_1"]).env("PATH", &path).run().await;
    assert!(out.stderr.contains("m_1"), "{}", out.stderr);
    let empty = scratch("no-tools");
    let out = lbx(&cp, &["ssh", "m-1"])
        .env("PATH", empty.display().to_string())
        .run()
        .await;
    assert!(
        out.stderr.contains("needs ssh on this machine"),
        "{}",
        out.stderr
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ssh_config_prints_a_host_entry_and_revoke_removes_the_key() {
    let vm = ssh_vm().await;
    let cp = control_plane(vm.endpoint());
    let (_dir, path) = fake_tools();
    let home = scratch("ssh-home");
    let home_arg = home.display().to_string();
    let out = lbx(&cp, &["--region", "us-west-2", "ssh", "m-1", "--config"])
        .env("PATH", &path)
        .env("HOME", &home_arg)
        .run()
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stdout.starts_with("Host lambox-m-1\n"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains("--region us-west-2 tcp-pipe m-1 2222"),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("IdentitiesOnly yes"), "{}", out.stdout);
    let keys = home.join(".lambox/ssh/m-1");
    assert!(keys.join("key").is_file() && keys.join("known_hosts").is_file());
    let pinned = std::fs::read_to_string(keys.join("known_hosts")).unwrap();
    assert!(
        pinned.starts_with("lambox-m-1 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFAKEHOSTKEY"),
        "{pinned}"
    );
    // A second run reuses the key.
    let before = std::fs::read_to_string(keys.join("key.pub")).unwrap();
    lbx(&cp, &["ssh", "m-1", "--config"])
        .env("PATH", &path)
        .env("HOME", &home_arg)
        .run()
        .await;
    assert_eq!(
        std::fs::read_to_string(keys.join("key.pub")).unwrap(),
        before
    );

    let out = lbx(&cp, &["ssh", "m-1", "--revoke"])
        .env("PATH", &path)
        .env("HOME", &home_arg)
        .run()
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stderr.contains("removed the key from m-1"),
        "{}",
        out.stderr
    );
    assert!(!keys.exists());
    let out = lbx(&cp, &["ssh", "m-1", "--revoke"])
        .env("HOME", &home_arg)
        .run()
        .await;
    assert!(
        out.stderr.contains("no --config key for m-1"),
        "{}",
        out.stderr
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ssh_revoke_deletes_the_local_key_when_the_vm_is_gone() {
    let cp = control_plane("http://127.0.0.1:1".into());
    let home = scratch("ssh-gone");
    let keys = home.join(".lambox/ssh/m-9");
    std::fs::create_dir_all(&keys).unwrap();
    std::fs::write(keys.join("key.pub"), "ssh-ed25519 AAAA x\n").unwrap();
    let out = lbx(&cp, &["ssh", "m-9", "--revoke"])
        .env("HOME", home.display().to_string())
        .run()
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stderr
            .contains("m-9 is not reachable; deleting the local key only"),
        "{}",
        out.stderr
    );
    assert!(!keys.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn ssh_config_without_a_home_is_an_error() {
    let vm = ssh_vm().await;
    let cp = control_plane(vm.endpoint());
    let (_dir, path) = fake_tools();
    let out = lbx(&cp, &["ssh", "m-1", "--config"])
        .env("PATH", &path)
        .env("HOME", "")
        .env("USERPROFILE", "")
        .run()
        .await;
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("HOME is not set"), "{}", out.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn ssh_config_and_revoke_print_json() {
    let vm = ssh_vm().await;
    let cp = control_plane(vm.endpoint());
    let (_dir, path) = fake_tools();
    let home = scratch("ssh-json");
    let home_arg = home.display().to_string();
    let out = lbx(&cp, &["--json", "ssh", "m-1", "--config"])
        .env("PATH", &path)
        .env("HOME", &home_arg)
        .run()
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.stdout.lines().count(), 1, "{}", out.stdout);
    let v: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(
        (
            v["event"].as_str(),
            v["microvmId"].as_str(),
            v["host"].as_str()
        ),
        (Some("ssh-config"), Some("m-1"), Some("lambox-m-1"))
    );
    assert!(
        v["config"]
            .as_str()
            .unwrap()
            .starts_with("Host lambox-m-1\n")
    );
    assert_eq!(
        v["keyDir"],
        home.join(".lambox/ssh/m-1").display().to_string()
    );
    for had_key in [true, false] {
        let out = lbx(&cp, &["--json", "ssh", "m-1", "--revoke"])
            .env("PATH", &path)
            .env("HOME", &home_arg)
            .run()
            .await;
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&out.stdout).unwrap(),
            serde_json::json!({"event": "revoked", "microvmId": "m-1", "hadKey": had_key})
        );
    }
}
