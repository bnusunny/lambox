# AGENTS.md

Guidance for coding agents working in this repository. Human contributors: see the [contributing guide](https://bnusunny.github.io/lmv/contributing.html); the rules are the same.

## The project

lmv is a CLI (`crates/lmv`), SDKs (Rust `crates/lambda-microvm`, Python `sdks/python`, Node.js `sdks/node`) and an in-guest daemon (`crates/lmv-init`) for AWS Lambda MicroVMs. The clients talk to the Lambda MicroVMs API for the control plane, and to `lmv-init` on port 9100 through the VM's platform endpoint for everything inside the VM. `docs/book/src/concepts/architecture.md` explains the pieces.

## Before you finish a change

Run the checks CI runs, from the repository root:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo xtask schema --check
cargo xtask types --check
python3 docs/book/cli_reference.py --check
```

If you touched an SDK, also run its tests, which need a real daemon (`cargo build -p lmv-init` first):

```sh
(cd sdks/python && python3 -m venv .venv && .venv/bin/pip install -e '.[test]' && .venv/bin/python -m pytest -q)
(cd sdks/node && npm ci && npm test)
```

New code needs tests: CI's `coverage` job requires 94% line coverage from the Rust workspace, the Python SDK and the Node.js SDK each. The contributing guide has the commands to check it locally.

If you touched the docs, build them: `mdbook build docs/book` (mdBook 0.5.4).

## Generated files: change the source, then regenerate

| File | Source | Regenerate with |
|---|---|---|
| `schema/*.schema.json` | `crates/lambda-microvm-proto` | `cargo xtask schema` |
| `sdks/python/src/lambda_microvms/_types.py`, `sdks/node/src/types.ts` | `schema/` | `cargo xtask types` |
| `docs/book/src/reference/cli.md` | `lmv --help` | `python3 docs/book/cli_reference.py` |
| `CHANGELOG.md` | commit messages | release-plz; never edit it by hand |

## Common changes

- **A protocol change** starts in `lambda-microvm-proto`. Then regenerate the schemas and SDK types, add valid and invalid cases to `schema/vectors/`, and update the daemon (`lmv-init`), the Rust SDK and both other SDKs together. A new field is optional so older peers keep working. Clients branch on error codes, never on messages, so do not change an existing code.
- **A CLI flag or command**: update `crates/lmv`, regenerate the CLI reference, and update the guide page under `docs/book/src/guides/` that covers it.
- **lmv-init** runs in the guest. It must build as a static musl binary (`cargo zigbuild -p lmv-init --target aarch64-unknown-linux-musl`), and Linux-only code is fine there.
- **The CLI and the Rust SDK** build for Linux, macOS and Windows. Put Unix-only APIs (`std::os::unix`, file modes) behind `#[cfg(unix)]` with a Windows fallback.

## Rules

- **Commits:** [Conventional Commits](https://www.conventionalcommits.org): `feat(ssh): ...`, `fix: ...`, `docs: ...`, `ci: ...`, `refactor: ...`, `test: ...`, `chore: ...`, with `!` for a breaking change. release-plz builds the changelog and the release notes from them.
- **Pull requests:** `main` is protected, so work on a branch and open a pull request. Use a Conventional Commits title.
- **Stage files by name.** Do not use `git commit -a` or `git add -A`; the working tree may hold unrelated work.
- **`unsafe`** is forbidden in every crate except `lmv-bpf`, which wraps `bpf(2)`. `lmv-init`'s other system calls go through `rustix`.
- **Network listeners** bind to `127.0.0.1` unless they must be reachable from elsewhere. That includes test servers.
- **Secrets** never go in code, logs or test fixtures. The daemon never logs credential values.
- **Comments** state the rule or invariant a reader needs, not the history of how the code got there. Put long reasoning in the PR description or a design note under `docs/design/`.
- **Tests** for large byte buffers compare length and the first differing index, not `assert_eq!` on the whole buffer.

## Live tests

`tools/e2e/` holds tests against real MicroVMs. They need an AWS account with Lambda MicroVMs and cost money. `.github/workflows/e2e.yml` runs the CLI, SDK and image suites nightly in the test account; never make it run on pull requests. Do not run the suites yourself unless you are asked to. When you do, record what they measured in `docs/design/PLATFORM-FINDINGS.md`, and terminate every VM you start.
