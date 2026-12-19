# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.2](https://github.com/bnusunny/lambox/compare/v0.2.1...v0.2.2) - 2026-12-19

### Added

- *(lbx)* lbx skill install writes the embedded agent skill ([#62](https://github.com/bnusunny/lambox/pull/62))
- *(init)* metacopy=on and sparse flushes for an overlay home ([#57](https://github.com/bnusunny/lambox/pull/57))

### Fixed

- review findings I-L of the home CLI and the home image workflow ([#60](https://github.com/bnusunny/lambox/pull/60))

## [0.2.1](https://github.com/bnusunny/lambox/compare/v0.2.0...v0.2.1) - 2026-12-18

### Added

- *(init)* a persistent home on S3 Files, with overlay and tar layouts ([#53](https://github.com/bnusunny/lambox/pull/53))
- *(lbx)* port-forward --reconnect ends when the VM is gone ([#46](https://github.com/bnusunny/lambox/pull/46))
- *(sync)* add lbx sync, a one-way push of local changes with --watch ([#44](https://github.com/bnusunny/lambox/pull/44))

### Fixed

- *(e2e)* stop the sync --watch job itself, not its timeout wrapper ([#52](https://github.com/bnusunny/lambox/pull/52))

### Other

- landing page and docs link move to lambox.awsguru.dev ([#47](https://github.com/bnusunny/lambox/pull/47))

### Added

- `lbx port-forward --reconnect` (off by default): the forward ends with exit status 6 when the VM is terminated or no longer exists, instead of resetting connections for ever, and with `--json` prints `reconnecting`, `reconnected` and `stopped` events. A forward without the flag is unchanged.

- `lbx sync LOCAL ID:/dir`: a one-way push that sends only the files that changed, with `--watch`, `--delete`, `--dry-run`, `--checksum`, `--exclude`, `--include` and `.gitignore` support. It needs the daemon's new `fs-manifest` feature (`GET /v1/fs/manifest`, `POST /v1/fs/remove`) and falls back to sending what changed since the last round on older images. The three SDKs gain `fs_manifest` and `fs_remove`. It runs on Linux, macOS and Windows: Windows files are sent as `0644` (`0755` for programs and `--executable` patterns), Windows symlinks and junctions are skipped, ignore patterns match without regard to case on macOS and Windows, and CI runs its tests on all three.

## [0.2.0](https://github.com/bnusunny/lambox/compare/v0.1.0...v0.2.0) - 2026-12-14

> **Output contract change, released as 0.2.0.** Errors and exit statuses of `lbx` changed, and
> `--json` now covers every command. Scripts that read the old behaviour need an update; see
> [Exit codes and errors](docs/book/src/reference/exit-codes.md).
>
> - With `--json`, a failure is one JSON object on **stderr** (`code`, `message`, `retryable`,
>   `hint`, `exitCode`). It used to be printed on stdout, without `retryable` and `hint`.
>   stdout is for results only.
> - `lbx` no longer exits 1 for every failure. It exits 2 for usage errors, 3 for missing or
>   expired AWS credentials, 4 for access denied, 5 for throttling, 6 for not found, 7 for a
>   wait that timed out and 8 for a platform or daemon failure. 1 is left for other failures.
>   Argument errors that exited 1 (for example `agent run` without `--task`, a malformed
>   `exec -e`, a bad `port-forward` spec) now exit 2. `exec` and `agent run` still exit with
>   the remote command's status (124 for `--timeout`).
> - `E_AWS` is split: `E_NO_CREDENTIALS`, `E_BAD_CREDENTIALS`, `E_ACCESS_DENIED`, `E_THROTTLED`,
>   `E_NOT_FOUND` and `E_PLATFORM` are new; `E_AWS` stays for other AWS errors.
> - `lbx exec --json` writes the command's output as `stdout` and `stderr` events and ends with
>   an `exit` event. Without `--json`, `exec` is unchanged.
> - Rust SDK: `Error::Aws` is now `Error::Aws { kind, message }` and `Error` has `Usage`,
>   `NotFound` and `Timeout` variants.

### Added

- `--json` on every command: `exec`, `cp`, `suspend`, `resume`, `terminate`, `port-forward`, `ssh --config`, `ssh --revoke`, and `image init`, `retire`, `restore`, `delete` and `logs`. Existing shapes did not change.
- `lbx --help` lists the exit codes, and the book has a page on them and on the error object.
- A failure without `--json` prints a `lbx: hint: ...` line when `lbx` knows what to do next.
- `lbx schema` prints every command, argument, flag, default, environment variable, exit code and `--json` output shape as one JSON document. It is read from the command line definitions, and CI fails when the checked-in `lbx-schema.json` differs.
- Instructions for coding agents to copy into an `AGENTS.md` or `CLAUDE.md` (`agent/lbx-agent-instructions.txt`), and `llms.txt` and `llms-full.txt` on the docs site, all generated and checked in CI. See [For coding agents](docs/book/src/guides/agent-files.md).
- `lbx image build --arch x86_64` builds an x86_64 image (default `arm64`). The `lambox-init` check is per architecture and names both when they differ. The Rust SDK's `ImageSpec` has an `arch` field.
- `LAMBOX_INIT_TCP_ALLOWED_PORTS` limits the guest ports a tunnel may reach. Unset keeps all ports open (before, only 9100 was refused). A refused port gets `403 E_TCP_PORT_DENIED` (not retryable; `lbx` exits 4), and a malformed list stops `lambox-init` with status 2.
- Opt-in keepalive in the Rust, Python (sync and asyncio) and Node.js SDKs: it polls `GET /v1/health` so a MicroVM with a short idle limit is not suspended while a port forward is quiet. `lbx port-forward` resets the local connection when the tunnel fails.
- `lbx image ensure` builds an image only when no ACTIVE version of that name was built from the same inputs (context digest, base image, architecture, memory, privilege, environment, egress connectors, KMS key). Otherwise it prints the existing version. The fingerprint is stored at the end of the version's description (`lbx-fp:<hex>`). Rust SDK: `ImageSpec::fingerprint`, `ImageSpec::description_with`, `image::reusable_version`, and `VersionInfo::description`.

### Fixed

- `lbx image build` prints each build's state change once, so a failed build's reason is no longer repeated when the builds fail a few seconds apart.
- The Python (sync and asyncio) and Node.js port forwards reset the local connection when the tunnel fails, instead of ending it cleanly, so a cut-short reply is no longer passed off as a whole one.

## [0.1.0](https://github.com/bnusunny/lambox/releases/tag/v0.1.0) - 2026-12-13

> **Breaking: renamed lmv to lambox, CLI `lbx`.** The project, crates and SDK packages are now
> `lambox`, the CLI is `lbx`, the daemon is `lambox-init`, the environment variables are
> `LAMBOX_*`, and the base image is `ghcr.io/bnusunny/lambox-base`. Images built with 0.0.1 must
> be rebuilt. See [Upgrading from 0.0.1](https://lambox.awsguru.dev/docs/upgrading.html) for
> every renamed name.

### Added

- start and stream an exec over one WebSocket (`lbx exec`, and the SDKs)
- `lbx run --execution-role`, and `run` can pin an image version
- `lbx image init` runs without an AWS region, and a Dockerfile that is `FROM lambox-base` needs neither a warning nor `--no-lambox-init`
- `lbx agent --help` names Claude Code, Codex and Kiro
- a Makefile for every check, run by CI, with a 94% line-coverage gate for the Rust workspace and both SDKs
- end-to-end tests against real MicroVMs, nightly in CI
- an mdBook documentation site, an `AGENTS.md`, and `SECURITY.md`
- the base image is published to GHCR, with `lambox-init` for arm64 and amd64
- build provenance attestation for release binaries

### Changed

- **breaking:** rename the project to lambox and the CLI to lbx (see above)
- the 0.1 stability statement: the `lbx` commands and protocol major version 1 are stable; the Rust crate API, SDK internals and plugin context fields are not
- the SDKs retry WebSocket handshakes that drop, and wait 10 s for each open
- the SDKs retry the endpoint's rate limit and stalled attempts
- the README is a front page, and the docs gained an upgrade page

### Fixed

- refuse an inactive image version before `RunMicrovm`, and report the execution role
- skip deleted images when an SDK looks an image up by name
- report a failed exec start, not the stdin send it broke
- fix several end-to-end test races and the CI role's trust and permissions

## [0.0.1](https://github.com/bnusunny/lambox/releases/tag/v0.0.1) - 2026-12-12

### Added

- add the Rust workspace skeleton

### Other

- Build lmv on Windows
- lmv ssh --config and --revoke
- lmv ssh: an SSH session into a MicroVM in one command
- lmv image: build and manage MicroVM images
- lmv agent run --pr: measured live, and a hint for a missing App permission
- lmv agent run --pr: open a pull request
- lmv agent run --tasks: many agents at once
- lmv agent run --agent codex|kiro; egress TTL expiry
- lmv agent run: a coding agent on a task in one command
- sessions with a cgroup BPF fence (credential broker step 1)
- lmv plugin mode: read SAM CLI's context, as sam microvm
- Drop the daemon's bearer token; check the peer instead
- lmv CLI and Rust SDK: run, exec, cp, port-forward, lifecycle
- license the project under Apache-2.0
