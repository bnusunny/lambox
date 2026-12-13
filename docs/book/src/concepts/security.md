# Access and security

## Who can use a VM

Access to a VM is the AWS permission to call `CreateMicrovmAuthToken` on it. The CLI and SDKs mint a short-lived token for the daemon's port (9100) and send every request through the platform endpoint, which checks it. `lambox-init` has no token or password of its own.

So the same IAM policies that govern the VM govern everything lbx does in it. To let someone use VMs without starting them, grant `CreateMicrovmAuthToken` (and `GetMicrovm`) on those VMs only.

## Inside the VM

- `lambox-init` listens on `127.0.0.1` and is reached through the platform's proxy. It serves requests that come from that proxy and refuses processes in the container that try to call it (403 `E_FORBIDDEN_PEER`). Commands run as root by default, so this keeps the daemon from being a way for an unprivileged process to become root.
- Anyone who can create a token for the VM can open a TCP tunnel to any port in the guest, unless the image limits them. Set `LAMBOX_INIT_TCP_ALLOWED_PORTS` (for example `8081`, or `8081,9000-9010`) in the image to list the only ports tunnels may reach. A tunnel to any other port is refused with 403 `E_TCP_PORT_DENIED`, which is not retryable. The daemon's own port and the credentials port are never reachable through a tunnel, whatever the list says. The list limits tunnels only: exec and file transfer still give a token holder a root shell, so it narrows what a port-forward-only caller can reach, not what a token holder can do.. With the list set, `lbx ssh` works only if `2222` is in it. See [Environment variables](../reference/environment.md).
- Commands run the given program directly, never through a shell, with an empty environment unless asked otherwise, and with a timeout the daemon enforces.
- File uploads and tar extraction stay beneath their target and never follow a symbolic link on the way.

## Sessions for coding agents

`lbx agent run` runs the agent as an unprivileged user in a session that `lambox-init` creates:

- a cgroup with a BPF program that allows only the session's network allow list (by name, `*.domain`, address or network) and always refuses the instance metadata service;
- AWS credentials from a session role narrowed by a session policy, served on a loopback endpoint only that session can use;
- a git credential for one repository, from a token vendor function, read-only unless the run pushes.

The design is in [`CREDENTIAL-BROKER.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/CREDENTIAL-BROKER.md).

## SSH

`lbx ssh` starts `sshd` on `127.0.0.1:2222` in the VM, so the daemon's authenticated tunnel is the only way to it. Keys are made per session and removed afterwards, the host key is pinned through the same channel, and password login is off. See [SSH and editors](../guides/ssh.md).

## On your machine

- `lbx port-forward` listens on loopback only.
- `lbx ssh --config` keeps its key in `~/.lambox/ssh/<id>/`, mode 0700.

## Reporting a vulnerability

Please report a security problem privately, not in a public issue: on the [repository](https://github.com/bnusunny/lambox), choose Security, then Report a vulnerability. See [SECURITY.md](https://github.com/bnusunny/lambox/blob/main/SECURITY.md).
