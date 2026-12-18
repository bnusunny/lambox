# AGENTS.md

Guidance for coding agents working in this repository. Human contributors: see the [contributing guide](https://lambox.awsguru.dev/docs/contributing.html); the rules are the same.

## The project

lambox is a CLI (`crates/lbx`), SDKs (Rust `crates/lambox`, Python `sdks/python`, Node.js `sdks/node`) and an in-guest daemon (`crates/lambox-init`) for AWS Lambda MicroVMs. The clients talk to the Lambda MicroVMs API for the control plane, and to `lambox-init` on port 9100 through the VM's platform endpoint for everything inside the VM. `docs/book/src/concepts/architecture.md` explains the pieces.

## Before you finish a change

Run the checks CI runs, from the repository root. CI runs the same `Makefile` targets.

```sh
make check      # fmt, clippy, workspace tests, generated files
make python     # if you touched the Python SDK
make node       # if you touched the Node.js SDK
make pr         # all of the above, plus the probe driver
```

New code needs tests: CI's `coverage` job requires 94% line coverage from the Rust workspace, the Python SDK and the Node.js SDK each. Check with `make -k coverage`.

If you touched the docs, build them: `make docs` (mdBook 0.5.4).

## Generated files: change the source, then regenerate

| File | Source | Regenerate with |
|---|---|---|
| `schema/*.schema.json` | `crates/lambox-proto` | `cargo xtask schema` |
| `sdks/python/src/lambox/_types.py`, `sdks/node/src/types.ts` | `schema/` | `cargo xtask types` |
| `docs/book/src/reference/cli.md` | `lbx --help` | `python3 docs/book/cli_reference.py` |
| `docs/book/src/lbx-schema.json`, `agent/lbx-agent-instructions.txt`, `llms.txt`, `llms-full.txt`, `skills/lambox/` | `lbx schema`, the book pages, `docs/book/agent-instructions.template.md`, `docs/book/skill/` | `python3 docs/book/agent_files.py` (after `cli_reference.py`) |
| `CHANGELOG.md` | commit messages | release-plz; never edit it by hand |

## Common changes

- **A protocol change** starts in `lambox-proto`. Then regenerate the schemas and SDK types, add valid and invalid cases to `schema/vectors/`, and update the daemon (`lambox-init`), the Rust SDK and both other SDKs together. A new field is optional so older peers keep working. Clients branch on error codes, never on messages, so do not change an existing code.
- **A CLI flag or command**: update `crates/lbx`, regenerate the CLI reference and then the agent files (`python3 docs/book/agent_files.py`), add a new command's `--json` output to `outputs()` in `crates/lbx/src/schema.rs`, and update the guide page under `docs/book/src/guides/` that covers it.
- **lambox-init** runs in the guest. It must build as a static musl binary (`cargo zigbuild -p lambox-init --target aarch64-unknown-linux-musl`), and Linux-only code is fine there.
- **The CLI and the Rust SDK** build for Linux, macOS and Windows. Put Unix-only APIs (`std::os::unix`, file modes) behind `#[cfg(unix)]` with a Windows fallback.

## Rules

- **Commits:** [Conventional Commits](https://www.conventionalcommits.org): `feat(ssh): ...`, `fix: ...`, `docs: ...`, `ci: ...`, `refactor: ...`, `test: ...`, `chore: ...`, with `!` for a breaking change. release-plz builds the changelog and the release notes from them.
- **Pull requests:** `main` is protected, so work on a branch and open a pull request. Use a Conventional Commits title.
- **Stage files by name.** Do not use `git commit -a` or `git add -A`; the working tree may hold unrelated work.
- **`unsafe`** is forbidden in every crate except `lambox-bpf`, which wraps `bpf(2)`. `lambox-init`'s other system calls go through `rustix`.
- **Network listeners** bind to `127.0.0.1` unless they must be reachable from elsewhere. That includes test servers.
- **Secrets** never go in code, logs or test fixtures. The daemon never logs credential values.
- **Comments** state the rule or invariant a reader needs, not the history of how the code got there. Put long reasoning in the PR description or a design note under `docs/design/`.
- **Tests** for large byte buffers compare length and the first differing index, not `assert_eq!` on the whole buffer.

## Live tests

`tools/e2e/` holds tests against real MicroVMs. They need an AWS account with Lambda MicroVMs and cost money. `.github/workflows/e2e.yml` runs the CLI, SDK and image suites nightly in the test account; never make it run on pull requests. Do not run the suites yourself unless you are asked to. When you do, record what they measured in `docs/design/PLATFORM-FINDINGS.md`, and terminate every VM you start.
