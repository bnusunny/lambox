//! `lbx ssh`: an SSH session into a MicroVM, over the daemon's TCP tunnel.
//!
//! The VM gets an `sshd` that listens on `127.0.0.1` only, so the one way to it is the
//! daemon's tunnel, which needs `CreateMicrovmAuthToken` for that VM (IAM). `sshd` takes
//! public keys only. Each `lbx ssh` makes a throwaway key, authorizes it for the session's
//! user, pins the VM's host key (read through the same authenticated channel), runs the local
//! `ssh` with `lbx tcp-pipe` as its `ProxyCommand`, and removes the key when `ssh` exits.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use lambox::proto::ExecStartRequest;
use lambox::{Daemon, Error, ExecEvent, Result};

/// The guest port `sshd` listens on, on loopback.
pub const DEFAULT_PORT: u16 = 2222;
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Sets up `sshd` as root: installs it with dnf when missing, writes its configuration and
/// host key under /run/lambox/ssh, authorizes the key for the user, starts it once per port,
/// and prints the host public key. Arguments: user, port, public key line.
const SETUP: &str = r#"set -eu
user=$1 port=$2 key=$3 d=/run/lambox/ssh
sshd=$(command -v sshd 2>/dev/null || echo /usr/sbin/sshd)
if [ ! -x "$sshd" ]; then
  if command -v dnf >/dev/null 2>&1; then
    echo "lbx: installing openssh-server in the VM" >&2
    dnf install -y openssh-server > /run/lambox-ssh-install.log 2>&1 || {
      tail -5 /run/lambox-ssh-install.log >&2; echo "installing openssh-server failed" >&2; exit 3; }
    sshd=/usr/sbin/sshd
  else
    echo "the image has no sshd and no dnf to install it: add openssh-server to the image" >&2
    exit 3
  fi
fi
id -u "$user" >/dev/null 2>&1 || { echo "the VM has no user $user" >&2; exit 4; }
mkdir -p "$d/keys"
chmod 755 "$d" "$d/keys"
[ -f "$d/host_ed25519" ] || ssh-keygen -q -t ed25519 -N '' -C lambox-host -f "$d/host_ed25519"
cat > "$d/sshd_config.$port" <<EOF
ListenAddress 127.0.0.1
Port $port
HostKey $d/host_ed25519
AuthorizedKeysFile $d/keys/%u
PubkeyAuthentication yes
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitRootLogin prohibit-password
UsePAM no
PidFile $d/sshd.$port.pid
Subsystem sftp internal-sftp
X11Forwarding no
EOF
f="$d/keys/$user"
touch "$f"
chmod 644 "$f"
grep -qxF "$key" "$f" || printf '%s\n' "$key" >> "$f"
# Without PAM, sshd refuses an account whose password field is locked ("!..."). "*" still
# allows no password, and lets the key in.
if grep -q "^$user:!" /etc/shadow 2>/dev/null; then
  sed -i "s/^$user:![^:]*:/$user:*:/" /etc/shadow
fi
pid=$(cat "$d/sshd.$port.pid" 2>/dev/null || true)
if [ -z "$pid" ] || ! kill -0 "$pid" 2>/dev/null; then
  "$sshd" -f "$d/sshd_config.$port" -E "$d/sshd.$port.log"
fi
cat "$d/host_ed25519.pub"
"#;

/// Removes one authorized key line. Arguments: user, public key line.
const REVOKE: &str = r#"f=/run/lambox/ssh/keys/$1
[ -f "$f" ] || exit 0
grep -vxF "$2" "$f" > "$f.tmp" || true
mv "$f.tmp" "$f"
"#;

pub struct SshArgs {
    pub id: String,
    pub user: String,
    pub port: u16,
    /// Passed on to `ssh`: options, or a remote command.
    pub extra: Vec<String>,
    /// The `lbx` global options the `ProxyCommand` must repeat: region, profile.
    pub global: Vec<String>,
}

pub fn valid_user(user: &str) -> bool {
    (1..=32).contains(&user.len())
        && user
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        && !user.starts_with('-')
}

/// Quote `s` for a POSIX shell: ssh runs a `ProxyCommand` with the user's shell.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./=:@".contains(&b))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// The `ProxyCommand` that carries ssh over the daemon's tunnel.
pub fn proxy_command(exe: &Path, global: &[String], id: &str, port: u16) -> String {
    let mut parts = vec![shell_quote(&exe.display().to_string())];
    parts.extend(global.iter().map(|g| shell_quote(g)));
    parts.extend(["tcp-pipe".into(), shell_quote(id), port.to_string()]);
    parts.join(" ")
}

/// The `known_hosts` line that pins the VM's host key, under its alias.
pub fn known_hosts_line(alias: &str, host_key: &str) -> Result<String> {
    let mut parts = host_key.split_whitespace();
    match (parts.next(), parts.next()) {
        (Some(kind), Some(key)) if kind.starts_with("ssh-") || kind.starts_with("ecdsa-") => {
            Ok(format!("{alias} {kind} {key}\n"))
        }
        _ => Err(Error::Invalid(
            "the VM did not print an SSH host key".into(),
        )),
    }
}

/// `ssh`'s arguments.
pub fn ssh_argv(dir: &Path, alias: &str, user: &str, proxy: &str, extra: &[String]) -> Vec<String> {
    let opt = |s: String| ["-o".to_string(), s];
    let mut argv = vec!["-i".to_string(), dir.join("key").display().to_string()];
    for o in [
        "IdentitiesOnly=yes".to_string(),
        format!("UserKnownHostsFile={}", dir.join("known_hosts").display()),
        "StrictHostKeyChecking=yes".into(),
        format!("HostKeyAlias={alias}"),
        format!("ProxyCommand={proxy}"),
        "ServerAliveInterval=30".into(),
    ] {
        argv.extend(opt(o));
    }
    argv.extend(["-l".to_string(), user.to_string(), alias.to_string()]);
    argv.extend(extra.iter().cloned());
    argv
}

/// Run a script as root (outside any session) and collect its status and output.
async fn root(daemon: &Daemon, script: &str, args: &[&str]) -> Result<(i32, String, String)> {
    let id = crate::exec::new_id()?;
    let mut argv = vec![
        "/bin/sh".to_string(),
        "-c".into(),
        script.into(),
        "lambox-ssh".into(),
    ];
    argv.extend(args.iter().map(|a| a.to_string()));
    let request = ExecStartRequest {
        id: id.clone(),
        argv,
        cwd: None,
        env: BTreeMap::from([("PATH".into(), PATH.into())]),
        inherit_image_env: false,
        user: None,
        group: None,
        stdin: false,
        timeout_sec: Some(300),
        kill_grace_sec: None,
        session: None,
    };
    let mut follower = daemon.exec_run(&request).await?;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    loop {
        match follower.next().await? {
            Some(ExecEvent::Stdout(b)) => out.extend_from_slice(&b),
            Some(ExecEvent::Stderr(b)) => err.extend_from_slice(&b),
            Some(ExecEvent::Gap { .. }) => {}
            Some(ExecEvent::Exit(r)) => {
                let _ = follower.ack().await;
                return Ok((
                    crate::exec::exit_status(&r),
                    String::from_utf8_lossy(&out).into_owned(),
                    String::from_utf8_lossy(&err).into_owned(),
                ));
            }
            None => {
                return Err(Error::Invalid(
                    "the exec stream ended without a result".into(),
                ));
            }
        }
    }
}

/// A private directory for the throwaway key and known_hosts, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self> {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).map_err(|e| Error::Invalid(e.to_string()))?;
        let name: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let path = std::env::temp_dir().join(format!("lambox-ssh-{name}"));
        private_dir(&path, false)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn need(tool: &str) -> Result<()> {
    let found = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(tool).is_file()))
        .unwrap_or(false);
    if found {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "lbx ssh needs {tool} on this machine (OpenSSH)"
        )))
    }
}

/// Make an ed25519 key pair at `dir/key`, and return the public key line.
fn keygen(dir: &Path, comment: &str) -> Result<String> {
    let status = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", comment, "-f"])
        .arg(dir.join("key"))
        .stdin(std::process::Stdio::null())
        .status()?;
    if !status.success() {
        return Err(Error::Invalid("ssh-keygen failed".into()));
    }
    Ok(std::fs::read_to_string(dir.join("key.pub"))?
        .trim()
        .to_string())
}

/// Start sshd in the VM, authorize `public` for the user, and write `dir/known_hosts` with
/// the VM's host key under `alias`.
async fn prepare(
    daemon: &Daemon,
    a: &SshArgs,
    public: &str,
    dir: &Path,
    alias: &str,
) -> Result<()> {
    let port = a.port.to_string();
    let (code, out, err) = root(daemon, SETUP, &[&a.user, &port, public]).await?;
    if code != 0 {
        return Err(Error::Invalid(format!(
            "setting up sshd in the VM failed ({code}): {}",
            err.trim()
        )));
    }
    for line in err.lines().filter(|l| l.starts_with("lbx:")) {
        eprintln!("{line}");
    }
    std::fs::write(
        dir.join("known_hosts"),
        known_hosts_line(alias, out.trim())?,
    )?;
    Ok(())
}

fn check(a: &SshArgs) -> Result<()> {
    if !valid_user(&a.user) {
        return Err(Error::Usage(format!("{:?} is not a user name", a.user)));
    }
    if !valid_id(&a.id) {
        return Err(Error::Usage(format!("{:?} is not a MicroVM id", a.id)));
    }
    Ok(())
}

pub fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

pub async fn run(daemon: &Daemon, a: SshArgs) -> Result<i32> {
    check(&a)?;
    need("ssh")?;
    need("ssh-keygen")?;
    let dir = TempDir::new()?;
    let public = keygen(&dir.0, &format!("lambox-ssh-{}", a.id))?;
    let alias = format!("lambox-{}", a.id);
    prepare(daemon, &a, &public, &dir.0, &alias).await?;
    let exe = std::env::current_exe()?;
    let proxy = proxy_command(&exe, &a.global, &a.id, a.port);
    let status = tokio::process::Command::new("ssh")
        .args(ssh_argv(&dir.0, &alias, &a.user, &proxy, &a.extra))
        .status()
        .await?;
    // The key stops working whatever ssh did.
    if let Err(e) = root(daemon, REVOKE, &[&a.user, &public]).await {
        eprintln!("lbx: could not remove the session's key from the VM: {e}");
    }
    Ok(status.code().unwrap_or(255))
}

// ------------------------------------------------------------------------- --config

/// Where `--config` keeps a VM's key and pinned host key: `~/.lambox/ssh/<id>/`.
pub fn config_dir(home: &Path, id: &str) -> PathBuf {
    home.join(".lambox").join("ssh").join(id)
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|h| !h.is_empty()))
        .map(PathBuf::from)
        .ok_or_else(|| Error::Invalid("HOME is not set".into()))
}

/// Creates a directory only this user can read, for ssh keys. `existing` allows it to be
/// there already (its mode is reset). On Windows the directory inherits the ACL of its
/// parent, which under the user's profile or temp directory is already private.
#[cfg(unix)]
fn private_dir(path: &Path, existing: bool) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(existing)
        .mode(0o700)
        .create(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn private_dir(path: &Path, existing: bool) -> std::io::Result<()> {
    std::fs::DirBuilder::new().recursive(existing).create(path)
}

/// A path in ssh_config: quoted when it has a space.
fn config_path(p: &Path) -> String {
    let s = p.display().to_string();
    if s.contains(' ') {
        format!("\"{s}\"")
    } else {
        s
    }
}

/// The `Host` entry for `~/.ssh/config`.
pub fn host_entry(alias: &str, user: &str, dir: &Path, proxy: &str) -> String {
    format!(
        "Host {alias}\n  HostName {alias}\n  HostKeyAlias {alias}\n  User {user}\n  IdentityFile {}\n  IdentitiesOnly yes\n  UserKnownHostsFile {}\n  StrictHostKeyChecking yes\n  ProxyCommand {}\n  ServerAliveInterval 30\n",
        config_path(&dir.join("key")),
        config_path(&dir.join("known_hosts")),
        proxy.replace('%', "%%"),
    )
}

/// `lbx ssh ID --config`: authorize a lasting key for the VM and print a `Host` entry that
/// `ssh`, `scp` and editors (VS Code Remote-SSH) can use. The key stays authorized until
/// `--revoke` or the VM ends.
pub async fn config(daemon: &Daemon, a: SshArgs, json: bool) -> Result<i32> {
    check(&a)?;
    need("ssh-keygen")?;
    let dir = config_dir(&home()?, &a.id);
    private_dir(&dir, true)?;
    let public = match std::fs::read_to_string(dir.join("key.pub")) {
        Ok(k) if dir.join("key").is_file() => k.trim().to_string(),
        _ => {
            let _ = std::fs::remove_file(dir.join("key"));
            let _ = std::fs::remove_file(dir.join("key.pub"));
            keygen(&dir, &format!("lambox-ssh-config-{}", a.id))?
        }
    };
    let alias = format!("lambox-{}", a.id);
    prepare(daemon, &a, &public, &dir, &alias).await?;
    let exe = std::env::current_exe()?;
    let entry = host_entry(
        &alias,
        &a.user,
        &dir,
        &proxy_command(&exe, &a.global, &a.id, a.port),
    );
    if json {
        let line = serde_json::json!({
            "event": "ssh-config",
            "microvmId": a.id,
            "host": alias,
            "keyDir": dir.display().to_string(),
            "config": entry,
        });
        println!("{line}");
    } else {
        print!("{entry}");
    }
    eprintln!(
        "lbx: add this to ~/.ssh/config, then `ssh {alias}` (or connect to {alias} in VS Code Remote-SSH). \
         The key stays authorized until `lbx ssh {} --revoke` or the VM ends.",
        a.id
    );
    Ok(0)
}

fn print_revoked(json: bool, id: &str, had_key: bool) {
    if json {
        let line = serde_json::json!({"event": "revoked", "microvmId": id, "hadKey": had_key});
        println!("{line}");
    }
}

/// `lbx ssh ID --revoke`: remove the `--config` key from the VM (when it is still reachable)
/// and delete it here.
pub async fn revoke(daemon: Option<&Daemon>, a: SshArgs, json: bool) -> Result<i32> {
    check(&a)?;
    let dir = config_dir(&home()?, &a.id);
    let public = match std::fs::read_to_string(dir.join("key.pub")) {
        Ok(k) => k.trim().to_string(),
        Err(_) => {
            eprintln!("lbx: no --config key for {}", a.id);
            print_revoked(json, &a.id, false);
            return Ok(0);
        }
    };
    match daemon {
        Some(d) => match root(d, REVOKE, &[&a.user, &public]).await {
            Ok((0, _, _)) => eprintln!("lbx: removed the key from {} ({})", a.id, a.user),
            Ok((code, _, err)) => eprintln!(
                "lbx: removing the key in the VM failed ({code}): {}",
                err.trim()
            ),
            Err(e) => eprintln!("lbx: could not reach {} to remove the key: {e}", a.id),
        },
        None => eprintln!(
            "lbx: {} is not reachable; deleting the local key only",
            a.id
        ),
    }
    std::fs::remove_dir_all(&dir)?;
    eprintln!("lbx: deleted {}", dir.display());
    print_revoked(json, &a.id, true);
    Ok(0)
}

/// `lbx tcp-pipe ID PORT`: stdin and stdout to a port in the VM, for ssh's `ProxyCommand`.
/// stdout carries tunnel bytes only; diagnostics go to stderr.
pub async fn pipe(daemon: &Daemon, port: u16) -> Result<i32> {
    let tunnel = daemon.tcp_open(port).await?;
    tunnel
        .relay_io(tokio::io::stdin(), tokio::io::stdout())
        .await?;
    Ok(0)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// Bytes from the VM reach a buffered writer (stdout is one) without waiting for more.
    #[tokio::test]
    async fn the_pipe_flushes_what_the_vm_sends() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let echo = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = echo.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut conn, _) = echo.accept().await.unwrap();
            let mut buf = [0u8; 64];
            let n = conn.read(&mut buf).await.unwrap();
            conn.write_all(&buf[..n]).await.unwrap();
            // Keep the connection open, as sshd does while it waits for the next packet.
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });
        let daemon = crate::cp::testing::local_daemon().await;
        let tunnel = daemon.tcp_open(port).await.unwrap();
        let (mut ours, theirs) = tokio::io::duplex(1024);
        let (theirs_rx, theirs_tx) = tokio::io::split(theirs);
        let buffered = tokio::io::BufWriter::new(theirs_tx);
        tokio::spawn(async move {
            let _ = tunnel.relay_io(theirs_rx, buffered).await;
        });
        ours.write_all(b"SSH-2.0-test\r\n").await.unwrap();
        let mut got = [0u8; 14];
        tokio::time::timeout(std::time::Duration::from_secs(5), ours.read_exact(&mut got))
            .await
            .expect("the echo was held in the writer's buffer")
            .unwrap();
        assert_eq!(&got, b"SSH-2.0-test\r\n");
    }

    #[test]
    fn the_config_entry_pins_the_host_and_uses_the_kept_key() {
        let dir = config_dir(Path::new("/home/me"), "microvm-1");
        assert_eq!(dir, Path::new("/home/me/.lambox/ssh/microvm-1"));
        let e = host_entry(
            "lambox-microvm-1",
            "agent",
            &dir,
            "lbx --region us-west-2 tcp-pipe microvm-1 2222",
        );
        for line in [
            "Host lambox-microvm-1",
            "  HostKeyAlias lambox-microvm-1",
            "  User agent",
            "  IdentityFile /home/me/.lambox/ssh/microvm-1/key",
            "  IdentitiesOnly yes",
            "  UserKnownHostsFile /home/me/.lambox/ssh/microvm-1/known_hosts",
            "  StrictHostKeyChecking yes",
            "  ProxyCommand lbx --region us-west-2 tcp-pipe microvm-1 2222",
        ] {
            assert!(e.lines().any(|l| l == line), "{line}\n{e}");
        }
        let spaced = host_entry("a", "root", Path::new("/my home/.lambox/ssh/m"), "x 100%");
        assert!(spaced.contains("IdentityFile \"/my home/.lambox/ssh/m/key\""));
        assert!(
            spaced.contains("ProxyCommand x 100%%"),
            "ssh expands % tokens"
        );
        assert!(
            valid_id("microvm-3db3e49a-152c")
                && !valid_id("../x")
                && !valid_id("a b")
                && !valid_id("")
        );
    }

    #[test]
    fn users_are_checked() {
        for ok in ["root", "agent", "ec2-user", "a_1"] {
            assert!(valid_user(ok), "{ok}");
        }
        for bad in [
            "",
            "-oProxyCommand=x",
            "a b",
            "a;b",
            "Root",
            "a$(x)",
            &"x".repeat(33),
        ] {
            assert!(!valid_user(bad), "{bad}");
        }
    }

    #[test]
    fn the_proxy_command_quotes_for_the_shell() {
        assert_eq!(shell_quote("plain-1.2/x"), "plain-1.2/x");
        assert_eq!(shell_quote("has space"), "'has space'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote("$(rm -rf /)"), "'$(rm -rf /)'");
        let cmd = proxy_command(
            Path::new("/opt/my tools/lbx"),
            &[
                "--region".into(),
                "us-west-2".into(),
                "--profile".into(),
                "harold".into(),
            ],
            "microvm-1",
            2222,
        );
        assert_eq!(
            cmd,
            "'/opt/my tools/lbx' --region us-west-2 --profile harold tcp-pipe microvm-1 2222"
        );
    }

    #[test]
    fn the_host_key_is_pinned_under_the_alias() {
        assert_eq!(
            known_hosts_line("lambox-m", "ssh-ed25519 AAAAC3Nz lambox-host").unwrap(),
            "lambox-m ssh-ed25519 AAAAC3Nz\n"
        );
        assert!(known_hosts_line("lambox-m", "").is_err());
        assert!(known_hosts_line("lambox-m", "no such file").is_err());
    }

    #[test]
    fn ssh_trusts_only_the_pinned_key_and_uses_only_the_throwaway_one() {
        let argv = ssh_argv(
            Path::new("/t"),
            "lambox-m",
            "root",
            "lbx tcp-pipe m 2222",
            &["uname".into()],
        );
        let joined = argv.join(" ");
        assert!(joined.starts_with("-i /t/key "));
        for o in [
            "IdentitiesOnly=yes",
            "UserKnownHostsFile=/t/known_hosts",
            "StrictHostKeyChecking=yes",
            "HostKeyAlias=lambox-m",
        ] {
            assert!(argv.iter().any(|a| a == o), "{o}");
        }
        assert!(argv.iter().any(|a| a == "ProxyCommand=lbx tcp-pipe m 2222"));
        assert!(joined.ends_with("-l root lambox-m uname"));
    }

    #[test]
    fn sshd_listens_on_loopback_with_keys_only() {
        for line in [
            "ListenAddress 127.0.0.1",
            "PasswordAuthentication no",
            "KbdInteractiveAuthentication no",
            "PermitRootLogin prohibit-password",
            "AuthorizedKeysFile $d/keys/%u",
        ] {
            assert!(SETUP.contains(line), "{line}");
        }
        assert!(!SETUP.contains("0.0.0.0") && !SETUP.contains("ListenAddress ::"));
        assert!(SETUP.contains("d=/run/lambox/ssh"));
    }
}
