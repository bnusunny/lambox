# lmv: the Lambda MicroVMs CLI

[![ci](https://github.com/bnusunny/lmv/actions/workflows/ci.yml/badge.svg)](https://github.com/bnusunny/lmv/actions/workflows/ci.yml)
[![release](https://img.shields.io/github/v/release/bnusunny/lmv?include_prereleases)](https://github.com/bnusunny/lmv/releases)
[![docs](https://img.shields.io/badge/docs-bnusunny.github.io%2Flmv-blue)](https://bnusunny.github.io/lmv/)

A CLI, SDKs and an in-guest daemon for [AWS Lambda MicroVMs](https://aws.amazon.com/lambda/). Start a MicroVM from an image, then work in it like any Linux machine: run commands, copy files, forward ports, open an SSH session, or hand it to a coding agent.

```sh
id=$(lmv run my-image)            # start a VM and wait until it is ready
lmv exec "$id" -- uname -a        # run a command; lmv exits with its status
lmv cp ./src "$id:/workspace"     # copy files in or out
lmv port-forward "$id" 5432       # 127.0.0.1:5432 here -> 5432 in the VM
lmv ssh "$id"                     # an interactive shell
lmv terminate "$id"
```

**Documentation: [bnusunny.github.io/lmv](https://bnusunny.github.io/lmv/)**

## Install

```sh
curl -sSfL https://github.com/bnusunny/lmv/releases/latest/download/install.sh | sh
```

The installer supports Linux, macOS and Windows (Git Bash) on x86_64 and arm64, verifies the download against the release's `SHA256SUMS`, and installs to `~/.local/bin` without root. Archives for each platform are on the [releases page](https://github.com/bnusunny/lmv/releases). See [Install](https://bnusunny.github.io/lmv/install.html) for the options.

Then follow the [quickstart](https://bnusunny.github.io/lmv/quickstart.html): build an image, start a VM, use it, end it.

## What's in it

| | |
|---|---|
| [**`lmv`**](https://bnusunny.github.io/lmv/guides/microvms.html) | The CLI: VMs, [images](https://bnusunny.github.io/lmv/guides/images.html), [SSH](https://bnusunny.github.io/lmv/guides/ssh.html) and [coding agents](https://bnusunny.github.io/lmv/guides/agents.html). Also a [SAM CLI plugin](https://bnusunny.github.io/lmv/guides/sam-plugin.html). |
| **`lmv-init`** | The daemon inside the VM, run as the image's entrypoint. It supervises your app, forwards the platform's lifecycle hooks, and serves exec, files, TCP tunnels and fenced sessions. |
| [**`lmv-base`**](https://bnusunny.github.io/lmv/guides/base-image.html) | `ghcr.io/bnusunny/lmv-base`: the Lambda MicroVMs Amazon Linux 2023 image with `lmv-init` as the entrypoint. |
| SDKs | [Rust](https://bnusunny.github.io/lmv/sdks/rust.html) (`lambda-microvm`), [Python](https://bnusunny.github.io/lmv/sdks/python.html) and [Node.js](https://bnusunny.github.io/lmv/sdks/node.html) (`lambda-microvms`): the control plane and the daemon client. |

Access to a VM is the IAM permission to call `CreateMicrovmAuthToken` on it; `lmv-init` has no credential of its own. See [Access and security](https://bnusunny.github.io/lmv/concepts/security.html).

## Status

Pre-release (0.0.x): expect breaking changes before 0.1. The CLI, SDKs and daemon are tested end to end against the service. Releases publish the CLI binaries and the base image; the SDKs are not on crates.io, PyPI or npm yet, and the binaries are not signed.

## Repository layout

| Path | Contents |
|---|---|
| `crates/lmv` | The CLI. |
| `crates/lmv-init` | The in-guest daemon. |
| `crates/lambda-microvm`, `crates/lambda-microvm-proto` | The Rust SDK and the protocol types. |
| `crates/lmv-plugin`, `crates/lmv-bpf`, `crates/lmv-testkit`, `crates/lmv-probe` | The SAM CLI plugin contract, session fences, conformance tests, a platform test server. |
| `sdks/python`, `sdks/node` | The Python and Node.js SDKs. |
| `schema/` | JSON Schemas and conformance vectors, generated from the protocol types. |
| `image/base` | The base image's Dockerfile. |
| `docs/book` | The documentation site (mdBook). |
| `docs/design` | Design notes and platform measurements. |
| `tools/` | Live end-to-end tests and the probe driver. |

## Contributing

```sh
make pr         # what main's required CI checks run
make help       # every target, including coverage and docs
```

Changes go through pull requests, with [Conventional Commits](https://www.conventionalcommits.org) messages. [Contributing](https://bnusunny.github.io/lmv/contributing.html) has the full set of checks, the SDK and live tests, and the generated files. Coding agents should read [`AGENTS.md`](AGENTS.md).

## License

Apache-2.0. See [`LICENSE`](LICENSE).
