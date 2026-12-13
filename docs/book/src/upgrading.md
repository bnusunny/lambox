# Upgrading from 0.0.1

Version 0.0.1 was published as **lmv**. Version 0.1.0 renames the project to **lambox** and the CLI to **lbx**. Nothing else about how the tool works changed in the rename, but every name below did. Update scripts, CI, Dockerfiles and SDK imports.

## What was renamed

| What | 0.0.1 | 0.1.0 |
|---|---|---|
| CLI | `lmv` | `lbx` |
| CLI release archives | `lmv-<target>` | `lbx-<target>` |
| In-guest daemon | `lmv-init` (`/usr/local/bin/lmv-init`) | `lambox-init` (`/usr/local/bin/lambox-init`) |
| `lbx image build` flags | `--lmv-init`, `--no-lmv-init` | `--lambox-init`, `--no-lambox-init` |
| Environment variables | `LMV_*`, `LMV_INIT_*` (`LMV_BUILD_ROLE`, `LMV_IMAGE_BUCKET`, `LMV_INIT_BIN`, `LMV_VERSION`, ...) | `LAMBOX_*`, `LAMBOX_INIT_*` (`LAMBOX_BUILD_ROLE`, `LAMBOX_IMAGE_BUCKET`, `LAMBOX_INIT_BIN`, `LAMBOX_VERSION`, ...). The suffix is unchanged. |
| Protocol header | `X-Lmv-Proto` | `X-Lambox-Proto` |
| Base image | `ghcr.io/bnusunny/lmv-base` | `ghcr.io/bnusunny/lambox-base` |
| Image build prefix in the bucket | `lmv-images` | `lambox-images` |
| lbx's local state | `~/.lmv/` (SSH keys in `~/.lmv/ssh/<id>/`) | `~/.lambox/` |
| Paths in the guest | `/run/lmv`, `/sys/fs/cgroup/lmv` | `/run/lambox`, `/sys/fs/cgroup/lambox` |
| Exec ids | `lmv-<12 hex>` | `lbx-<12 hex>` |
| Rust SDK | crate `lambda-microvm` | crate `lambox` |
| Rust protocol crate | `lambda-microvm-proto` | `lambox-proto` |
| Python SDK | `lambda-microvms`, `import lambda_microvms` | `lambox`, `import lambox` |
| Node.js SDK | `lambda-microvms` | `lambox` |
| Repository and docs | `bnusunny/lmv`, `bnusunny.github.io/lmv` | `bnusunny/lambox`, `bnusunny.github.io/lambox` |

Names that belong to AWS did not change: the `lambda-microvms` service name, the `aws-sdk-lambdamicrovms` and `@aws-sdk/client-lambda-microvms` packages, and the `lambda-microvms` WebSocket subprotocol.

## Rebuild your images

Images built with 0.0.1 contain `lmv-init`. Rebuild them for 0.1.0, either `FROM ghcr.io/bnusunny/lambox-base:0` or with `lbx image build --lambox-init`. Do not mix a 0.0.1 image with `lbx` 0.1.0 or the new SDKs.

This is a support statement, not a tested failure. What the code shows is that the protocol major version is 1 on both sides and that neither daemon checks the protocol header, so plain calls may still reach an old daemon. The renamed guest paths (`/run/lambox`, `/sys/fs/cgroup/lambox`), environment variables and exec ids are where an old image and the new client disagree, and sessions and `lbx ssh` depend on them. 0.1.0 was not run against a 0.0.1 image.

## Move your setup

1. Install `lbx` ([Install](install.md)) and remove `lmv`.
2. Rename the `LMV_*` variables in your shell profile and CI to `LAMBOX_*`.
3. In Dockerfiles, change `FROM ghcr.io/bnusunny/lmv-base` to `FROM ghcr.io/bnusunny/lambox-base`, and `lmv-init` to `lambox-init`.
4. Rebuild each image with `lbx image build`. New builds upload under `lambox-images/`. If your build role is limited to the old `lmv-images/` prefix, allow the new one.
5. Replace the SDK packages and imports ([Rust](sdks/rust.md), [Python](sdks/python.md), [Node.js](sdks/node.md)).
6. Optionally delete `~/.lmv/`. Keys there belong to VMs that 0.1.0 cannot reach.

## Compatibility between lbx and lambox-init

The protocol major version, 1, is the compatibility contract. A client refuses a daemon of another major version, and `lbx health` shows both. New features are added to the protocol without changing the major version, and a daemon lists them in `features`, so an older client ignores what it does not know and a newer client checks `features` before it relies on one.

Only the combinations that ship together are tested. Use the `lambox-base` image of the same release as `lbx` (the tag `0.1.0` for `lbx` 0.1.0, or `0.1` to take patch releases), and rebuild images when you move to a new minor version.

## What is stable

See [Status](introduction.md#status) for what 0.1 promises.
