# SSH and editors

## One session

```sh
lbx ssh "$id"                    # a shell as root
lbx ssh "$id" -u ec2-user        # as another user
lbx ssh "$id" -- -L 8080:localhost:8080   # after --: ssh options or a remote command
lbx ssh "$id" -- uptime
```

`lbx ssh` needs OpenSSH on your machine. In the VM it starts an `sshd` that listens on `127.0.0.1:2222` only (`--port` changes it), so the only way in is the daemon's tunnel and the IAM permission behind it. If the image has no `sshd`, the first session installs `openssh-server` with `dnf`.

Each session:
1. makes a throwaway key and authorizes it for the user;
2. pins the VM's host key, read through the same authenticated channel, so there is no trust-on-first-use prompt;
3. removes the key when `ssh` exits.

`sshd` accepts keys only. For a user whose password is locked (`!`), lbx changes the field to `*`: still no password login, but the key is accepted.

## A Host entry for ssh, scp and VS Code

```sh
lbx ssh "$id" --config >> ~/.ssh/config
ssh lambox-"$id"
scp ./file lambox-"$id":/tmp/
rsync -a ./src/ lambox-"$id":/workspace/
```

`--config` prints a `Host lambox-<id>` entry instead of connecting, for any tool that reads `~/.ssh/config`, including VS Code Remote-SSH. Its key and pinned host key are kept in `~/.lambox/ssh/<id>/` (mode 0700). Running `--config` again reuses them. The entry's `ProxyCommand` repeats `--region` and `--profile`, so it works from any shell.

The key stays authorized until you revoke it or the VM ends:

```sh
lbx ssh "$id" --revoke
```

`--revoke` removes the key in the VM when it can reach it, and always deletes the local copy.
