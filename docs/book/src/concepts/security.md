# Access and security

## Who can use a VM

Access to a VM is the AWS permission to call `CreateMicrovmAuthToken` on it. The CLI and SDKs mint a short-lived token for the daemon's port (9100) and send every request through the platform endpoint, which checks it. `lmv-init` has no token or password of its own.

So the same IAM policies that govern the VM govern everything lmv does in it. To let someone use VMs without starting them, grant `CreateMicrovmAuthToken` (and `GetMicrovm`) on those VMs only.

## Inside the VM

- `lmv-init` listens on `127.0.0.1` and is reached through the platform's proxy. It serves requests that come from that proxy and refuses processes in the container that try to call it (403 `E_FORBIDDEN_PEER`). Commands run as root by default, so this keeps the daemon from being a way for an unprivileged process to become root.
- Commands run the given program directly, never through a shell, with an empty environment unless asked otherwise, and with a timeout the daemon enforces.
- File uploads and tar extraction stay beneath their target and never follow a symbolic link on the way.

## Sessions for coding agents

`lmv agent run` runs the agent as an unprivileged user in a session that `lmv-init` creates:

- a cgroup with a BPF program that allows only the session's network allow list (by name, `*.domain`, address or network) and always refuses the instance metadata service;
- AWS credentials from a session role narrowed by a session policy, served on a loopback endpoint only that session can use;
- a git credential for one repository, from a token vendor function, read-only unless the run pushes.

The design is in [`CREDENTIAL-BROKER.md`](https://github.com/bnusunny/lmv/blob/main/docs/design/CREDENTIAL-BROKER.md).

## SSH

`lmv ssh` starts `sshd` on `127.0.0.1:2222` in the VM, so the daemon's authenticated tunnel is the only way to it. Keys are made per session and removed afterwards, the host key is pinned through the same channel, and password login is off. See [SSH and editors](../guides/ssh.md).

## On your machine

- `lmv port-forward` listens on loopback only.
- `lmv ssh --config` keeps its key in `~/.lmv/ssh/<id>/`, mode 0700.

## Reporting a vulnerability

Please report a security problem privately to the maintainer, [@bnusunny](https://github.com/bnusunny), not in a public issue.
