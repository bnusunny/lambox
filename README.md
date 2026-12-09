# lmv

CLI, SDKs and an in-guest daemon for AWS Lambda MicroVMs. Design stage: nothing here runs against the service yet.

| Part | Name | State |
|---|---|---|
| CLI (also a SAM CLI plugin) | `lmv` | skeleton: `lmv plugin-manifest` |
| In-guest daemon (container entrypoint) | `lmv-init` | skeleton |
| Rust SDK | `lambda-microvm` | skeleton: protocol version check |
| Protocol types | `lambda-microvm-proto` | draft v0 types |
| Plugin contract | `lmv-plugin` | manifest and schema check |
| Conformance runner | `lmv-testkit` | placeholder |
| Python and Node.js SDKs | `lambda-microvms` | not started |
| Base image | `lmv-base` | not started |

Design documents are in [`docs/design`](docs/design):
- [`PROTOCOL-DRAFT.md`](docs/design/PROTOCOL-DRAFT.md): the wire protocol between the clients and `lmv-init`.
- [`SUPERVISOR-AND-HOOKS.md`](docs/design/SUPERVISOR-AND-HOOKS.md): `lmv-init` as `ENTRYPOINT`, app supervision and lifecycle hook forwarding.
- [`WORKSPACE-AND-RELEASE.md`](docs/design/WORKSPACE-AND-RELEASE.md): crate layout, versioning, release plan.
- [`CONTEXT-SCHEMA-ADDITION.md`](docs/design/CONTEXT-SCHEMA-ADDITION.md): the `microvm_images` addition to SAM CLI's plugin context.
- [`NAMING.md`](docs/design/NAMING.md): names and their status.
- [`TEST-PLAN.md`](docs/design/TEST-PLAN.md): live tests for the unverified platform assumptions.

The design documents refer to a separate research note that is not in this repository.

## Build

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The toolchain is pinned in `rust-toolchain.toml`.

## Status notes

- License: Apache-2.0, see [`LICENSE`](LICENSE).
- `unsafe_code` is forbidden workspace-wide. `lmv-init` will need a small reviewed exception for system calls.
- The CI workflow uses a tag-pinned `actions/checkout`. Pin it by commit before the repository becomes public.
