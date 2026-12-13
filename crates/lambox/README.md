# lambox

Rust SDK for AWS Lambda MicroVMs.

- `Microvms`: the control plane (run, get, list, suspend, resume, terminate, wait), over `aws-sdk-lambdamicrovms`.
- `Daemon`: the client for the `lambox-init` daemon in a VM: exec with output that follows reconnects, files and tar, and TCP tunnels.
- `image` and `package`: MicroVM images, from a build-context directory to a built version.
- `proto`: the protocol types, re-exported from [`lambox-proto`](https://crates.io/crates/lambox-proto).

```sh
cargo add lambox tokio --features tokio/macros,tokio/rt-multi-thread
```

A runnable example is in [`examples/quickstart.rs`](examples/quickstart.rs). Documentation: <https://bnusunny.github.io/lambox/sdks/rust.html>. Source and issues: <https://github.com/bnusunny/lambox>.

Licensed under Apache-2.0.
