# lambox: the Lambda MicroVMs CLI

[![ci](https://github.com/bnusunny/lambox/actions/workflows/ci.yml/badge.svg)](https://github.com/bnusunny/lambox/actions/workflows/ci.yml)
[![release](https://img.shields.io/github/v/release/bnusunny/lambox?include_prereleases)](https://github.com/bnusunny/lambox/releases)
[![docs](https://img.shields.io/badge/docs-lambox.awsguru.dev%2Fdocs-blue)](https://lambox.awsguru.dev/docs/)

A CLI, SDKs and an in-guest daemon for [AWS Lambda MicroVMs](https://aws.amazon.com/lambda/). Start a MicroVM from an image, then work in it like any Linux machine: run commands, copy files, forward ports, open an SSH session, or hand it to a coding agent.

```sh
id=$(lbx run my-image)            # start a VM and wait until it is ready
lbx exec "$id" -- uname -a        # run a command; lbx exits with its status
lbx cp ./src "$id:/workspace"     # copy files in or out
lbx sync --watch ./src "$id:/workspace"   # keep a directory in sync
lbx port-forward "$id" 5432       # 127.0.0.1:5432 here -> 5432 in the VM
lbx ssh "$id"                     # an interactive shell
lbx terminate "$id"
```

**Documentation: [lambox.awsguru.dev/docs](https://lambox.awsguru.dev/docs/)**

## Install

```sh
curl -sSfL https://github.com/bnusunny/lambox/releases/latest/download/install.sh | sh
```

The installer supports Linux, macOS and Windows (Git Bash) on x86_64 and arm64, verifies the download against the release's `SHA256SUMS`, and installs to `~/.local/bin` without root. Archives for each platform are on the [releases page](https://github.com/bnusunny/lambox/releases). See [Install](https://lambox.awsguru.dev/docs/install.html) for the options.

To teach your coding agent to use `lbx`, install the [agent skill](https://lambox.awsguru.dev/docs/guides/agent-skill.html). If you already have `lbx`, run this. It writes the skill that matches your installed `lbx` version and needs no Node.js and no network. Add `--agent kiro-cli` or `--agent codex` for another agent. After you upgrade `lbx`, run it again with `--force` to refresh the copy:

```sh
lbx skill install --agent claude-code
```

Without `lbx` yet, or for another agent, use the `skills` installer (needs Node.js). Use `-a claude-code`, `-a kiro-cli` or `-a codex` to pick the agent:

```sh
npx skills add bnusunny/lambox --skill lambox -g -a claude-code -y
```

**What you need:**

- An AWS account in a Region where Lambda MicroVMs is available: 21 Regions as of 2026-12-23, including us-east-1, us-west-2 and eu-west-1. The list grows; see [AWS Capabilities by Region](https://builder.aws.com/build/capabilities).
- AWS credentials that `lbx` can read (environment, `~/.aws` files or SSO) with permission for the Lambda MicroVMs calls you make.
- An S3 bucket for image build contexts, and an IAM build role that `lambda.amazonaws.com` can assume. The [quickstart](https://lambox.awsguru.dev/docs/quickstart.html) creates both.
- Optional: an execution role if the VM needs AWS access. Without one it has none.

Then follow the [quickstart](https://lambox.awsguru.dev/docs/quickstart.html): build an image, start a VM, use it, end it.

## What's in it

| | |
|---|---|
| [**`lbx`**](https://lambox.awsguru.dev/docs/guides/microvms.html) | The CLI: VMs, [images](https://lambox.awsguru.dev/docs/guides/images.html), [SSH](https://lambox.awsguru.dev/docs/guides/ssh.html) and [coding agents](https://lambox.awsguru.dev/docs/guides/agents.html). Also a [SAM CLI plugin](https://lambox.awsguru.dev/docs/guides/sam-plugin.html). |
| **`lambox-init`** | The daemon inside the VM, run as the image's entrypoint. It supervises your app, forwards the platform's lifecycle hooks, and serves exec, files, TCP tunnels and fenced sessions. |
| [**`lambox-base`**](https://lambox.awsguru.dev/docs/guides/base-image.html) | `ghcr.io/bnusunny/lambox-base`: the Lambda MicroVMs Amazon Linux 2023 image with `lambox-init` as the entrypoint. |
| SDKs | [Rust](https://lambox.awsguru.dev/docs/sdks/rust.html) (`lambox`), [Python](https://lambox.awsguru.dev/docs/sdks/python.html) and [Node.js](https://lambox.awsguru.dev/docs/sdks/node.html) (`lambox`): the control plane and the daemon client. |

Access to a VM is the IAM permission to call `CreateMicrovmAuthToken` on it; `lambox-init` has no credential of its own. See [Access and security](https://lambox.awsguru.dev/docs/concepts/security.html).

## Status

Version 0.2.2. The CLI, SDKs and daemon are tested end to end against the service. Releases publish the CLI binaries and the base image. The SDKs are on crates.io, PyPI and npm as `lambox`. The binaries are not signed.

- **Stable:** the `lbx` commands and their flags, and protocol major version 1 between the clients and `lambox-init`. A breaking change to either needs a new minor version before 1.0 and is called out in the changelog.
- **Not yet stable:** the Rust crate API, the SDKs' internals, and the fields of the SAM CLI plugin context.

Coming from 0.0.1 (`lmv`)? See [Upgrading from 0.0.1](https://lambox.awsguru.dev/docs/upgrading.html). To report a vulnerability, see [SECURITY.md](SECURITY.md).

## Repository layout

| Path | Contents |
|---|---|
| `crates/lbx` | The CLI. |
| `crates/lambox-init` | The in-guest daemon. |
| `crates/lambox`, `crates/lambox-proto` | The Rust SDK and the protocol types. |
| `crates/lambox-plugin`, `crates/lambox-bpf`, `crates/lambox-testkit`, `crates/lambox-probe` | The SAM CLI plugin contract, session fences, conformance tests, a platform test server. |
| `sdks/python`, `sdks/node` | The Python and Node.js SDKs. |
| `schema/` | JSON Schemas and conformance vectors, generated from the protocol types. |
| `image/base` | The base image's Dockerfile. |
| `image/home` | The Dockerfile of the `lambox-home` image that `lbx run --home` starts. |
| `docs/book` | The documentation site (mdBook). |
| `docs/design` | Design notes and platform measurements. |
| `tools/` | Live end-to-end tests and the probe driver. |

## Contributing

```sh
make pr         # what main's required CI checks run
make help       # every target, including coverage and docs
```

Changes go through pull requests, with [Conventional Commits](https://www.conventionalcommits.org) messages. [Contributing](https://lambox.awsguru.dev/docs/contributing.html) has the full set of checks, the SDK and live tests, and the generated files. Coding agents should read [`AGENTS.md`](AGENTS.md).

## License

Apache-2.0. See [`LICENSE`](LICENSE).
