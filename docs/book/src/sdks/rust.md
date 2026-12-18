# Rust SDK

The `lambox` crate is the SDK the CLI is built on:

- `Microvms`: the control plane (run, get, list, suspend, resume, terminate, wait), over `aws-sdk-lambdamicrovms`.
- `Daemon`: the client for `lambox-init` in a VM: exec with output that follows reconnects, files and tar, and TCP tunnels.
- `image` and `package`: MicroVM images, from a build-context directory to a built version.
- `proto`: the protocol types, re-exported from `lambox-proto`.

The crate is on crates.io as `lambox`, with `lambox-proto` for the protocol types:

```sh
cargo add lambox tokio --features tokio/macros,tokio/rt-multi-thread
```

## Example

This is [`crates/lambox/examples/quickstart.rs`](https://github.com/bnusunny/lambox/blob/main/crates/lambox/examples/quickstart.rs), which CI compiles:

```rust
{{#include ../../../../crates/lambox/examples/quickstart.rs}}
```

Run it with:

```sh
cargo run -p lambox --example quickstart -- my-image
```

## Notes

- `Microvms::from_env(profile, region)` reads the usual AWS configuration.
- `Microvms::daemon` returns a client for the VM's platform endpoint, which authenticates with platform auth tokens for port 9100 (`CreateMicrovmAuthToken`). `Daemon::wait_ready` waits until the daemon reports `ready`.
- Exec ids are chosen by the client. Repeating an identical start request returns the existing exec, so a retry after a dropped connection is safe.
- `Daemon::exec_follow` yields `Stdout`, `Stderr`, `Gap` (bytes the daemon's buffer dropped) and `Exit` events, and reconnects from the last byte it received.
- `Daemon::exec_run` starts an exec and returns its follower. On a daemon that lists `exec-start-stream` in its health, the start and the output share one WebSocket, so a command costs one request against the VM endpoint's request rate instead of three. On older daemons it falls back to `exec_start` plus `exec_follow`. Call `ExecFollower::ack` after the exit to release the exec.
- `Daemon::fs_manifest(dir, hashes)` lists what is under a directory (path, type, size, mode, mtime, and a SHA-256 per file when asked) and `Daemon::fs_remove(dir, names)` removes names beneath it, confined to it. A daemon serves them when its health lists `fs-manifest` (`FEATURE_FS_MANIFEST`). `lbx sync` is built on them and on `tar_upload`.
- `Daemon::home_put(&spec)`, `home_get()` and `home_flush()` set up, read and flush a persistent home, the same as `lbx run --home`. A daemon serves them when its health lists `home`. See the [persistent home guide](../guides/persistent-home.md).
- `Daemon::keepalive(interval)` keeps the VM from an idle suspend while the handle (or a clone) lives, by asking for its health every `interval`. It is off by default; see [Keep a VM from suspending](../guides/microvms.md#keep-a-vm-from-suspending).
- `Daemon::forward(remote_port, local_port)` listens on `127.0.0.1` and opens a tunnel for each local connection, so it keeps working across a suspend and resume. Connections in flight at the suspend are reset. `PortForward::errors()` lists the failures.
- The API docs: `cargo doc -p lambox --open`.
