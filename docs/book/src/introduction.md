# lambox: the Lambda MicroVMs CLI

lambox is a command-line tool, a set of SDKs and an in-guest daemon for [AWS Lambda MicroVMs](https://aws.amazon.com/lambda/). It lets you start a MicroVM from an image, then work inside it the way you would on any Linux machine: run commands, copy files, forward ports and open an SSH session.

```sh
id=$(lbx run my-image)            # start a VM and wait until it is ready
lbx exec "$id" -- uname -a        # run a command; lbx exits with its status
lbx cp ./src "$id:/workspace"     # copy files in or out
lbx ssh "$id"                     # an interactive shell
lbx terminate "$id"
```

## What you need

- An AWS account in a Region where Lambda MicroVMs is available: 21 Regions as of 2026-12-23, including us-east-1, us-west-2 and eu-west-1. The list grows; see [AWS Capabilities by Region](https://builder.aws.com/build/capabilities).
- AWS credentials that `lbx` can read (environment, `~/.aws` files or SSO), with permission for the Lambda MicroVMs calls you make.
- An S3 bucket for image build contexts, and an IAM build role that `lambda.amazonaws.com` can assume. The [quickstart](quickstart.md) creates both.
- Optional: an execution role if the VM needs AWS access. Without one it has none.

[Install lbx](install.md), then follow the [quickstart](quickstart.md).

## The parts

| Part | What it is |
|---|---|
| `lbx` | The CLI. Also runs as a [SAM CLI plugin](guides/sam-plugin.md). |
| `lambox-init` | The daemon inside the VM. It is the image's entrypoint, supervises your app, forwards the platform's lifecycle hooks to it, and serves exec, files and TCP tunnels. |
| `lambox-base` | A [base image](guides/base-image.md): the Lambda MicroVMs Amazon Linux 2023 image with `lambox-init` as the entrypoint. |
| `lambox` | The SDKs, for [Rust](sdks/rust.md) (the CLI is built on it), [Python](sdks/python.md) and [Node.js](sdks/node.md). |

Every command works on any VM whose image runs `lambox-init`, from any machine, as long as your AWS identity may call `CreateMicrovmAuthToken` on that VM. [Access and security](concepts/security.md) explains why that is the only credential.

## Status

lambox is at version 0.2.2. The CLI, the SDKs and the daemon are tested end to end against the service, and each release publishes the CLI for Linux, macOS and Windows plus the base image. The SDKs are on crates.io, PyPI and npm as `lambox`.

- **Stable:** the `lbx` commands and their flags, and protocol major version 1 between the clients and `lambox-init`. A breaking change to either needs a new minor version before 1.0 and is called out in the changelog.
- **Not yet stable:** the Rust crate API, the SDKs' internals, and the fields of the SAM CLI plugin context.

Coming from 0.0.1, when the tool was called lmv? See [Upgrading from 0.0.1](upgrading.md).
