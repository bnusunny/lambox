# How lbx works

```text
 your machine                                   Lambda MicroVM
┌──────────────────────┐   HTTPS / WebSocket   ┌───────────────────────────────┐
│ lbx CLI, or an SDK   │ ───────────────────▶  │ platform endpoint (auth token)│
│                      │                       │            │                  │
│ control plane calls ─┼──▶ Lambda MicroVMs    │            ▼  port 9100       │
│ (run, get, suspend)  │    API                │ lambox-init  (PID 1, entrypoint) │
└──────────────────────┘                       │   ├─ your app (CMD), hooks    │
                                               │   ├─ exec, files, tar         │
                                               │   ├─ TCP tunnels              │
                                               │   └─ sessions (agents)        │
                                               └───────────────────────────────┘
```

## Two planes

- **Control plane.** Starting, listing, suspending, resuming and terminating VMs, and building images, are Lambda MicroVMs API calls, made with your AWS credentials.
- **Data plane.** Everything inside a VM goes to `lambox-init` on port 9100, through the VM's platform endpoint, with an auth token from `CreateMicrovmAuthToken`.

## lambox-init

`lambox-init` is the image's entrypoint, so it runs as the VM's first process. It:

- **supervises the app** given as the image's `CMD`: starts it, reaps it, and by default exits with the app's status so the platform ends the VM;
- **answers the platform's lifecycle hooks** (ready, run, suspend, resume, terminate) on port 9100, and forwards them to the app when the app serves its own;
- **runs commands** with output kept in a per-command buffer (8 MiB per stream by default), so a client that reconnects after a suspend and resume carries on from the last byte it received;
- **moves files**: single files atomically, directories as tar streams confined to their target;
- **carries TCP tunnels** to ports inside the VM, for `port-forward` and `ssh`;
- **runs sessions**: an unprivileged user with a cgroup network fence and brokered AWS and git credentials, for coding agents.

## The protocol

The clients and `lambox-init` speak a versioned HTTP and WebSocket protocol. `lbx health` shows the protocol version. A client refuses a daemon whose protocol major version it does not speak and says which side to update.

The protocol types live in the `lambox-proto` crate. From them:
- `cargo xtask schema` writes JSON Schemas to `schema/`;
- `cargo xtask types` generates the Python and Node.js SDKs' types from those schemas;
- `schema/vectors/*.json` hold language-neutral valid and invalid cases, which the Rust, Python and Node.js tests all run.

CI fails if a committed schema or generated type file is stale. The wire format is specified in [`PROTOCOL-DRAFT.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/PROTOCOL-DRAFT.md).

## The crates

| Crate | Role |
|---|---|
| `lbx` | The CLI. |
| `lambox-init` | The in-guest daemon. |
| `lambox` | The Rust SDK: control plane, daemon client, images. |
| `lambox-proto` | Protocol types, the source of the schemas. |
| `lambox-plugin` | The SAM CLI plugin contract: manifest and context. |
| `lambox-bpf` | The `bpf(2)` calls behind session fences, the only crate allowed `unsafe`. |
| `lambox-testkit` | Runs `schema/vectors` against the schemas and the Rust types. |
| `lambox-probe` | A test server that stands in for `lambox-init` in platform tests. |
| `xtask` | Code generation: `cargo xtask schema`, `cargo xtask types`. |
