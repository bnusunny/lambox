# lmv: the Lambda MicroVMs CLI

lmv is a command-line tool, a set of SDKs and an in-guest daemon for [AWS Lambda MicroVMs](https://aws.amazon.com/lambda/). It lets you start a MicroVM from an image, then work inside it the way you would on any Linux machine: run commands, copy files, forward ports and open an SSH session.

```sh
id=$(lmv run my-image)            # start a VM and wait until it is ready
lmv exec "$id" -- uname -a        # run a command; lmv exits with its status
lmv cp ./src "$id:/workspace"     # copy files in or out
lmv ssh "$id"                     # an interactive shell
lmv terminate "$id"
```

## The parts

| Part | What it is |
|---|---|
| `lmv` | The CLI. Also runs as a [SAM CLI plugin](guides/sam-plugin.md). |
| `lmv-init` | The daemon inside the VM. It is the image's entrypoint, supervises your app, forwards the platform's lifecycle hooks to it, and serves exec, files and TCP tunnels. |
| `lmv-base` | A [base image](guides/base-image.md): the Lambda MicroVMs Amazon Linux 2023 image with `lmv-init` as the entrypoint. |
| `lambda-microvm` | The [Rust SDK](sdks/rust.md), which the CLI is built on. |
| `lambda-microvms` | The [Python](sdks/python.md) and [Node.js](sdks/node.md) SDKs. |

Every command works on any VM whose image runs `lmv-init`, from any machine, as long as your AWS identity may call `CreateMicrovmAuthToken` on that VM. [Access and security](concepts/security.md) explains why that is the only credential.

## Status

lmv is pre-release (0.0.x). The CLI, the SDKs and the daemon are tested end to end against the service, and each release publishes the CLI for Linux, macOS and Windows plus the base image. The SDKs are not on crates.io, PyPI or npm yet. Expect breaking changes before 0.1.
