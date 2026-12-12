# lmv

CLI, SDKs and an in-guest daemon for AWS Lambda MicroVMs. Pre-release: the CLI, the Rust SDK and the daemon run end to end against the service (`tools/e2e/cli-e2e.sh`). Releases publish the CLI binaries and the base image (below); the SDKs are not on crates.io, PyPI or npm yet.

| Part | Name | State |
|---|---|---|
| CLI (also a SAM CLI plugin) | `lmv` | `run`, `list`, `get`, `health`, `suspend`, `resume`, `terminate`, `exec`, `cp`, `port-forward`, `plugin-manifest`. Plugin mode reads SAM CLI's context (region, profile, samconfig, the image), tested through SAM CLI's own launcher; SAM CLI does not mount `sam microvm` yet |
| In-guest daemon (container entrypoint) | `lmv-init` | supervisor, hooks, health, exec, files, TCP tunnel. Verified in MicroVMs |
| Rust SDK | `lambda-microvm` | control plane, daemon client (exec that follows reconnects, files, tar, tunnels) |
| Protocol types | `lambda-microvm-proto` | v1 types, JSON Schemas generated into `schema/` |
| Plugin contract | `lmv-plugin` | manifest and schema check |
| Conformance runner | `lmv-testkit` | runs `schema/vectors` against the schemas and the Rust types |
| Live-test server | `lmv-probe` | built. Ran in MicroVMs in the first live round |
| Live-test driver | `tools/probe-driver` | Python, runs the checks against any probe URL |
| Python SDK | `lambda-microvms` (`sdks/python`) | control plane over boto3, daemon client (commands with output that follows reconnects, files, tar, port forwarding). Sync and asyncio (`lambda_microvms.aio`) APIs. Types generated from `schema/`, passes `schema/vectors`. Verified against a real MicroVM (`tools/e2e/python_sdk_e2e.py`, `tools/e2e/python_sdk_aio_e2e.py`) |
| Node.js SDK | `lambda-microvms` (`sdks/node`) | control plane over the AWS SDK for JavaScript v3, daemon client (commands with output that follows reconnects, files, tar, port forwarding). TypeScript, ESM, Node 22 or later. Types generated from `schema/`, passes `schema/vectors`. Verified against a real MicroVM (`tools/e2e/node_sdk_e2e.mjs`) |
| Base image | `lmv-base` | not published. `image/probe/variants/init` is a test image with the same layout |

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

## Install

```sh
curl -sSfL https://github.com/bnusunny/lmv/releases/latest/download/install.sh | sh
```

The installer picks the build for your OS and CPU (Linux, macOS or Windows under Git Bash; x86_64 or arm64), checks it against the release's `SHA256SUMS`, and installs `lmv` to `~/.local/bin` without root. `LMV_VERSION=v0.1.0` pins a release and `LMV_INSTALL_DIR` changes the directory. Or download an archive from the [releases page](https://github.com/bnusunny/lmv/releases). Each release also carries `lmv-init-aarch64-unknown-linux-musl.tar.gz`, the guest daemon for `lmv image build --lmv-init`, and pushes the base image `ghcr.io/bnusunny/lmv-base:<version>` (arm64 and amd64): the Lambda MicroVMs AL2023 base with `lmv-init` as the entrypoint, so a Dockerfile can start `FROM` it and add only its own `CMD`.

Releasing: [release-plz](https://release-plz.dev) (`.github/workflows/release-plz.yml`, configured in `release-plz.toml`) keeps a release PR open that bumps the workspace version and updates `CHANGELOG.md` from the commits since the last `v*` tag. Merging it tags `v<version>` and runs `.github/workflows/release.yml`, which builds the six targets, tests the installer against them, and publishes the release. Conventional commit prefixes (`feat:`, `fix:`) sort the changelog. Cargo's rules for 0.x versions mean every release is a patch until 0.1, and after that only a breaking change (`feat!:`) bumps the minor version. To choose a version, commit it to `[workspace.package]` and the release PR follows it. Pushing a `v<version>` tag by hand also releases, and running `release.yml` by hand builds and tests without publishing.

## Using the CLI

The image must have `lmv-init` as its entrypoint (`ENTRYPOINT ["/usr/local/bin/lmv-init", "--"]`, the app as `CMD`). AWS credentials and the region come from the usual AWS configuration, or `--profile` and `--region`.

```sh
id=$(lmv run my-image)                  # waits until the daemon is ready, prints the id
lmv exec "$id" -- uname -a              # exits with the command's status
printf data | lmv exec -i "$id" -- cat  # -i forwards stdin
lmv cp ./src "$id:/workspace"           # files or directories, either direction
lmv port-forward "$id" 15432:5432       # 127.0.0.1:15432 here -> 5432 in the VM
lmv ssh "$id"                           # an SSH session (-u USER; after -- go ssh options or a command)
lmv ssh "$id" --config >> ~/.ssh/config # a Host entry for ssh, scp and VS Code Remote-SSH; --revoke ends it
lmv terminate "$id"
```

Access to a VM is the AWS permission to call `CreateMicrovmAuthToken` on it: the CLI mints a token for the daemon's port (9100) through the platform endpoint, and the daemon has no token of its own. So the commands work on any VM whose image runs `lmv-init`, from any machine, whoever started it. Inside the VM the daemon serves root and refuses unprivileged processes (403 `E_FORBIDDEN_PEER`), so it is never a way to gain root there. `lmv exec` reconnects its output stream when a suspend and resume drops it, from the last byte it received. Transfers into and out of a 512 MiB VM settle at about 2 to 3 MiB/s after the first few MiB (`docs/design/PLATFORM-FINDINGS.md`).

`lmv ssh` needs OpenSSH on this machine. In the VM it starts an `sshd` that listens on `127.0.0.1:2222` only (`--port`), installing `openssh-server` with `dnf` the first time when the image lacks it, so the only way to it is the daemon's tunnel and the IAM permission behind it. Each session makes a throwaway key, authorizes it for the user (`/run/lmv/ssh/keys/<user>`), pins the VM's host key read through the same channel, and removes the key when `ssh` exits; `sshd` takes keys only. A user whose password field is locked (`!`) gets `*` instead, which still allows no password but lets the key in. The session ends when the VM suspends, like every tunnel.

`lmv ssh ID --config` prints a `Host lmv-ID` entry instead of connecting, for `ssh`, `scp`, `rsync` and editors such as VS Code Remote-SSH. Its key and pinned host key live in `~/.lmv/ssh/ID/` (mode 0700), and the key stays authorized in the VM until `lmv ssh ID --revoke` (which also deletes the local copy, even when the VM has already ended) or the VM ends. Running `--config` again reuses the key. The entry's `ProxyCommand` repeats `--region` and `--profile`, so it works from any shell.

## Images: `lmv image`

```sh
lmv image init ./my-image                 # a starter Dockerfile with lmv-init as the entrypoint
lmv image build ./my-image --name my-image \
  --build-role arn:aws:iam::123456789012:role/my-build-role \
  --bucket my-artifact-bucket --lmv-init ./lmv-init
lmv run my-image                           # the latest active version
lmv run my-image --image-version 1         # or a pinned one
lmv image versions my-image
lmv image delete my-image
```

- `build` adds the `lmv-init` binary (`--lmv-init PATH` or `LMV_INIT_BIN`, checked to be a static aarch64 build) to the directory, zips it the same way every time (honouring `.dockerignore`), uploads it to `s3://BUCKET/PREFIX/NAME/<sha256>.zip` (skipped when it is already there), and creates the image or builds a new version with `lmv-init`'s hooks. It waits for both Graviton builds, and on a failure prints each build's reason and the end of the build log. `--privileged` is needed for `lmv agent run` images; `--no-lmv-init` is for a Dockerfile that gets `lmv-init` itself.
- The build role must be trusted by `lambda.amazonaws.com`, read the bucket prefix, and write `/aws/lambda-microvms/*` logs (`image/probe/iam/`). `lmv` creates no roles or buckets. `LMV_BUILD_ROLE` and `LMV_IMAGE_BUCKET` can stand in for the flags.
- Also: `lmv image list [--managed]`, `get`, `logs [--follow]`, `retire`/`restore NAME VERSION` (an inactive version cannot be started), and `delete [--version V]`. Versions are named `1.0`, `2.0`, ...; `1` works for `1.0`. Design and measurements: `docs/design/IMAGES.md`.

## A coding agent on a task: `lmv agent run`

One command starts a VM, runs Claude Code on Bedrock on a task in a fenced session, streams what it does, and terminates the VM:

```sh
lmv agent run my-agent-image \
  --repo OWNER/NAME --git-vendor my-github-vendor \
  --execution-role arn:aws:iam::123456789012:role/my-exec-role \
  --session-role arn:aws:iam::123456789012:role/my-agent-role \
  --allow registry.npmjs.org \
  --task "Fix the failing test in sdks/node and explain the cause"
```

- `--agent claude` (default), `codex` or `kiro`. Claude Code and Codex run on Bedrock through the session role: Codex with its built-in `amazon-bedrock-runtime` provider and `us.openai.gpt-6-astra` by default (`--model`), and no OpenAI login. Kiro CLI runs on Kiro's own service with `KIRO_API_KEY` from this machine's environment (a paid Kiro plan); `lmv` passes the key to that one exec and nowhere else, and needs no `--session-role` for it.
- The image needs `lmv-init`, git and `additionalOsCapabilities: ["ALL"]` (see `image/probe/variants/agent`, which bakes in all three agents). An agent the image lacks is installed first.
- The agent's AWS calls use `--session-role`, narrowed to Bedrock `InvokeModel` (or `--session-policy`). Its git token comes from the `--git-vendor` Lambda function and covers `--repo` only. The VM's execution role must be allowed to assume the one and invoke the other.
- Network: Bedrock in the region, github.com with `--repo`, and each `--allow` (`egress: allow`, `docs/design/CREDENTIAL-BROKER.md` §16). `--egress open` lifts the list; the metadata service stays refused.
- The agent works on a new branch (`--branch`, default `lmv/agent-<id>`). At the end its changes are saved as a patch here (apply with `git am`), or with `--push` committed and pushed to that branch, or with `--pr` pushed and opened as a pull request against the default branch, with the task and the agent's summary as its description. The pull request is opened by the GitHub App behind `--git-vendor`, which then needs the Pull requests: read and write permission. `--keep` leaves the VM running.
- Many tasks at once: `--tasks tasks.json --parallel 3` runs each task in its own VM and session, with every output line labelled `[name]`, and ends with a table (task, agent, result, time, patch or branch). The file is a JSON array of tasks, each a string or `{"name", "task", "branch", "agent", "model"}`, or a text file with one task per line. The other options apply to every task; each gets its own branch, `lmv/agent-<name>-<id>` by default. Every task is checked before any VM starts, and the exit status is 0 only when all of them succeed.
- `LMV_EXECUTION_ROLE`, `LMV_SESSION_ROLE` and `LMV_GIT_VENDOR` can stand in for the flags. `--json` prints Claude Code's own `stream-json` lines and a final `{"event":"agent", ...}`.

## Status notes

- License: Apache-2.0, see [`LICENSE`](LICENSE).
- `unsafe_code` is forbidden workspace-wide except in `lmv-bpf`, which holds the `bpf(2)` calls for session fences; `lmv-init`'s other system calls go through `rustix`.
- The CI workflow uses a tag-pinned `actions/checkout`. Pin it by commit before the repository becomes public.

## Schemas and conformance vectors

`cargo xtask schema` writes `schema/<Type>.schema.json` from the types in `lambda-microvm-proto`, and `cargo xtask schema --check` (run in CI) fails when a committed file is stale. `schema/vectors/*.json` are language-neutral cases (valid and invalid) for each type. `lmv-testkit` checks each case against the schema and the Rust type. `cargo xtask types` generates the SDKs' types from the same schemas (`sdks/python/src/lambda_microvms/_types.py` and `sdks/node/src/types.ts`), `--check` (run in CI) fails when either is stale, and the Python and Node.js tests run the same vector files.

## Python SDK

```python
from lambda_microvms import Microvms

vms = Microvms(region="us-west-2")
vm = vms.run("my-image")                 # waits until the daemon is ready
d = vms.daemon(vm.microvm_id)
r = d.run(["python3", "-c", "print(6 * 7)"])
print(r.exit_code, r.stdout)
d.upload("/workspace/data.csv", open("data.csv", "rb"), mkdirs=True)
with d.forward(5432) as fwd:             # 127.0.0.1:<fwd.port> here -> 5432 in the VM
    ...
vms.terminate(vm.microvm_id)
```

The same operations for asyncio are in `lambda_microvms.aio` (`AsyncMicrovms`, `AsyncDaemon`): `await d.run(...)`, `async for` over a download or an exec's events, `async with d.forward(5432) as fwd`. Exec streams and tunnels run on the event loop; the short calls run in a worker thread through the sync client.

Requires Python 3.10 or later, `boto3>=1.43.35` (the first release with the `lambda-microvms` model; it needs Python 3.10) and `websockets>=14.2` (earlier releases can drop the last frames of an exec's output when the daemon closes the stream). CI tests both the newest versions and those floors. Tests: `cargo build -p lmv-init`, then `pip install -e 'sdks/python[test]'` and `pytest` in `sdks/python`; they run against a real `lmv-init`.

## Live platform tests

`lmv-probe` stands in for `lmv-init` when testing the platform (`docs/design/TEST-PLAN.md`). `tools/probe-driver` drives it. Locally:

```sh
cargo build -p lmv-probe
cd tools/probe-driver && python3 -m venv .venv && .venv/bin/pip install -e '.[test]'
.venv/bin/python -m pytest
```

The probe image and static builds exist (`image/probe`). The first live round ran on 2026-12-09, see `docs/design/PLATFORM-FINDINGS.md`.
