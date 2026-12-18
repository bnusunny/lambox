# Working with MicroVMs

Every command takes `--region` and `--profile`, and `--json` for machine-readable output. The full flag list is in the [CLI reference](../reference/cli.md).

## Start, inspect and end

```sh
id=$(lbx run my-image)                    # prints the id once lambox-init is ready
lbx run my-image --image-version 2        # a pinned version (2 means 2.0); it must be ACTIVE
lbx list
lbx get "$id"                             # includes the execution role
lbx health "$id"                          # the daemon's version, protocol and features
lbx suspend "$id"
lbx resume "$id"
lbx terminate "$id"
```

`lbx run` options that shape the VM's life:

| Option | Default | Meaning |
|---|---|---|
| `--idle-timeout SECONDS` | 900 | Seconds without outside traffic before the VM suspends. |
| `--suspended-for SECONDS` | 300 | How long a suspended VM is kept before it ends. |
| `--no-auto-resume` | off | Do not resume a suspended VM when a request arrives. |
| `--max-duration SECONDS` | 3600 | The most a VM may live. |
| `--egress-connector ARN` | none | A network connector for outbound traffic. Repeatable. |
| `--execution-role ARN` | none (`LAMBOX_EXECUTION_ROLE`) | The IAM role the VM runs as. Without one the VM has no AWS access and no runtime logs. You need `iam:PassRole` on it. |
| `--payload TEXT` | none | Delivered to your app's own `/run` hook. |
| `--no-wait` | off | Return once the platform accepts the VM, without waiting for the daemon. |

## Run commands

```sh
lbx exec "$id" -- uname -a                       # lbx exits with the command's status
printf 'data' | lbx exec -i "$id" -- cat         # -i forwards stdin
lbx exec "$id" -e GREETING=hi -- sh -c 'echo $GREETING'
lbx exec "$id" --cwd /workspace -u nobody --timeout 60 -- ls
```

- The daemon runs the program directly, never through a shell, so use `sh -c` for pipes and variables.
- A command starts with an empty environment plus `-e` values. `--inherit-env` starts from the image's environment instead.
- `--timeout` is enforced inside the VM, so a dropped connection never leaves a command running forever. A timed-out command exits 124.
- If the VM suspends and resumes while a command runs, `lbx exec` reconnects and carries on from the last byte it received.

## Copy files

```sh
lbx cp ./src "$id:/workspace"        # a file or a directory, into the VM
lbx cp "$id:/workspace/out" ./out    # and back
```

Directories travel as tar streams. The daemon confines extraction to the target directory: it never follows a symbolic link on the way, and it refuses a link that would point out of the target. Files keep their permission bits on Linux and macOS.

Transfers into and out of a 512 MiB VM settle at about 2 to 3 MiB/s after the first few MiB. For large data, have the VM fetch it itself, from S3 or a registry.

## Keep a directory in sync

```sh
lbx sync ./src "$id:/workspace"                   # push what changed, once
lbx sync --watch ./src "$id:/workspace"           # and again after every local change
lbx sync --dry-run --delete ./src "$id:/workspace" # show what would be sent and removed
```

`lbx sync` is a one-way push. The contents of the local directory go into the VM's directory, which is created if it is missing. It lists the VM's directory first and sends only the files that differ, in one upload, so a round costs two requests whatever the number of files (the VM's endpoint allows about 8 to 11 requests a second on a 512 MiB VM). Files are compared by size, permission bits and modification time; `--checksum` compares SHA-256 contents instead. A file modified in the last two seconds is sent again, because its second-resolution time cannot prove it unchanged.

- **What is left out.** `.git`, anything a `.gitignore` in the tree matches, and anything matched by `--exclude PATTERN` (`.gitignore` syntax, repeatable). `--include PATTERN` sends a path anyway; to bring back something inside an ignored directory, include the directory too (`--include build/`). `--no-gitignore` stops reading `.gitignore` files.
- **`--delete`** removes what the VM's directory has and the local one does not, but never anything outside that directory, and never a path the filters leave out (an app's cache directory survives). It is refused for `/`. Without it, nothing is removed except an entry whose type changed (a directory that became a file, or the reverse), which has to be replaced.
- **Symlinks** are sent as symlinks and never followed. One whose target is absolute or leaves the synced directory is skipped, with a warning, as the VM's daemon would refuse it. A symlink already in the VM is replaced, never written through. From Windows every symlink and junction is skipped with a warning.
- **Permissions** are kept on Linux and macOS. Windows has no permission bits, so there files go as `0644` and directories as `0755`, except `.exe`, `.com`, `.bat`, `.cmd`, `.ps1` and `.sh` files and anything `--executable PATTERN` names, which go as `0755`. Files in the VM belong to the image's default user.
- **`--watch`** syncs once, then waits for changes, collects a burst for `--debounce` milliseconds (200 by default) and syncs only what the watcher saw written. It watches the synced directories only, so ignored directories such as `node_modules` cost no watches. Ctrl-C (or SIGTERM) stops it and prints a summary. If the VM suspends, the next change resumes it (when auto-resume is on) and the round compares against the VM's real state. If a round fails with something retryable, `--watch` tries again after 1 s, doubling to 15 s.
- **Linux, macOS and Windows.** The VM is always Linux; paths on the wire are `/`-separated relative names, whatever the local separator or drive letter. A name the VM cannot hold (more than 255 bytes) is skipped with a warning. On macOS and Windows, patterns in `.gitignore` and `--exclude` match without regard to case, and of two names that differ only by case, which only a case-sensitive directory can hold, the first in byte order is sent and the other skipped. Contents are hashed as bytes, so CRLF files compare as they are. Times are compared in whole seconds, and a file modified in the last 3 seconds is sent again, which covers FAT volumes with 2 s resolution. `--watch` uses inotify, FSEvents or ReadDirectoryChangesW; an editor's save through a temporary file and a flood of events are one round.
- **Older images.** A daemon without the `fs-manifest` feature gets a tar of what changed since the last round of this run (the first round sends everything), and `--delete` is refused. Rebuild the image on a newer base to get the full behaviour.

With `--json`, every round prints a `synced` event (`uploaded`, `bytes`, `removed`, `unchanged`, `skipped`, `requests`, and the paths), and `--watch` adds `watching`, `error` and `stopped` events. See `lbx schema`.

## Forward a port

```sh
lbx port-forward "$id" 5432          # 127.0.0.1:5432 here -> 5432 in the VM
lbx port-forward "$id" 15432:5432    # a different local port
lbx port-forward "$id" 0:8080        # any free local port; lbx prints it
```

The local end listens on loopback only. Each local connection opens its own tunnel, so the forward keeps running when the VM suspends and resumes, and you do not run the command again. Connections open at the suspend are reset (the client sees `ECONNRESET` and not a clean end, so a cut reply is not taken for a whole one). The next connection dials a new tunnel: the platform resumes the VM for it, which takes a few seconds the first time. The SDKs' `forward` behave the same way.

### `--reconnect`

A forward already survives a suspend and resume (above) and does not end when the VM is terminated: every connection is reset and the process keeps listening. `--reconnect` is for a forward that runs unattended. It is off by default. With it:

- The local listener stays bound on the same port for the life of the process.
- A connection that cannot open a tunnel is reset, as before, and each connection still retries inside its own 60-second window (the platform's auto-resume wakes a suspended VM). Lbx adds no retry loop of its own and no health ping: the next try is the next local connection.
- After each failure `lbx` asks the control plane for the VM's state. If the VM is `TERMINATING` or `TERMINATED`, or the control plane no longer knows it, `lbx` exits with status 6 (`E_NOT_FOUND`). Any other state, including `SUSPENDED` (a VM started with `--no-auto-resume` stays suspended), keeps the forward running.
- With `--json`, a failed connection prints `{"event":"reconnecting","microvmId","state","attempt","message"}` (`attempt` counts failures since a connection last worked), the next connection that works prints `{"event":"reconnected","microvmId","after"}`, and the forward ends with `{"event":"stopped","microvmId","reason":"signal"|"gone"}` before the error object on stderr.

## Suspend and resume

To keep a directory across suspend, termination and relaunch, use a [persistent home](persistent-home.md).

The platform suspends an idle VM and keeps its memory, then resumes it on the next request. Running commands survive a suspend. A tunnel does not: connections through `lbx port-forward` are reset and an SSH session ends. The forward itself keeps listening, as described above; reconnect the SSH session after the resume.

### Keep a VM from suspending

The platform counts a request from outside as activity. Work inside the VM does not, and neither does a tunnel or an exec stream that is open with no traffic on it (in the measurements, `PLATFORM-FINDINGS.md` T24, a VM with an idle 60 s limit and an open silent tunnel suspended at 68 s). To hold a VM while your program uses it, ask the SDK for a keepalive: it requests the daemon's health at the interval you give, for as long as you hold the handle.

```python
d = vms.daemon(vm.microvm_id, keepalive=30)   # seconds; set it to half the idle timeout or less
...
d.close()                                      # stop it, for example before suspend()
```

Node takes `vms.daemon(id, { keepalive: 30 })` and `d.close()`. Rust takes `daemon.keepalive(Duration::from_secs(30))?` and stops when the last clone is dropped. The option is off by default. A failed request is skipped and the next one tries again. A request to a VM you suspended resumes it (with auto-resume on), so close the handle before you suspend on purpose. `lbx` has no keepalive.
