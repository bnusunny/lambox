# Contributing

## Set up

You need `rustup` (the toolchain is pinned in `rust-toolchain.toml` and installs itself), Python 3.10 or later for the Python SDK and the probe driver, and Node.js 22 or later for the Node.js SDK. Cross builds for the guest use [`cargo-zigbuild`](https://github.com/rust-cross/cargo-zigbuild) with zig 0.14.

## The checks CI runs

The `Makefile` holds every check, and CI runs the same targets. `make help` lists them.

| Target | Runs |
|---|---|
| `make pr` | Everything `main`'s required checks run: the four below. |
| `make check` | `cargo fmt --check`, clippy with warnings as errors, the workspace tests, and the generated-file checks (schemas, SDK types, CLI reference). |
| `make python` | The Python SDK's tests, in `sdks/python/.venv`, against a real `lambox-init`. `PY_PINS="websockets==14.2"` adds requirements, as CI does for the oldest supported versions. |
| `make node` | The Node.js SDK's tests, against a real `lambox-init`. |
| `make probe` | The probe driver's tests, against `lambox-probe`. |
| `make coverage` | The coverage gate below. |
| `make docs` | Builds this site. |

## Coverage

CI's `coverage` job requires at least 94% line coverage from each of the Rust workspace, the Python SDK and the Node.js SDK. The Rust figure leaves out the crates that never ship (`lambox-probe`, `lambox-testkit`, `xtask`); their tests still run. `make -k coverage` reports all three even when one is under, and `make coverage-rust`, `coverage-python` or `coverage-node` runs one. Rust coverage needs `cargo install cargo-llvm-cov` and `rustup component add llvm-tools-preview`.

## Generated files

Do not edit these by hand; change the source and regenerate:

| File | Source | Command |
|---|---|---|
| `schema/*.schema.json` | `crates/lambox-proto` | `cargo xtask schema` |
| `sdks/python/src/lambox/_types.py`, `sdks/node/src/types.ts` | `schema/` | `cargo xtask types` |
| `docs/book/src/reference/cli.md` | `lbx --help` | `python3 docs/book/cli_reference.py` |
| `CHANGELOG.md` | commit messages | release-plz |

## Live tests

Platform behaviour is tested against real MicroVMs with the scripts in `tools/e2e`, for example `tools/e2e/cli-e2e.sh IMAGE` and `tools/e2e/image_probe.py`. They need an AWS account with Lambda MicroVMs and cost money. Record what they measure in `docs/design/PLATFORM-FINDINGS.md`.

`.github/workflows/e2e.yml` runs the CLI, Python, Node.js and `lbx image` suites nightly, and on demand from the Actions tab, in the project's test account:
- It builds `lambox-init`, `lambox-probe` and `lbx` from the commit, builds an image from them (`lmv-ci-e2e`), and runs the CLI, Python, Python asyncio and Node.js suites against it, one job after another. The `lbx image` suite, which builds its own images, runs beside them, and the two builds run side by side. A failing suite does not stop the others.
- A final job, after all the others, terminates every VM started from a test image and deletes `lmv-ci-e2e`, also when a test failed.
- It never runs on pull requests. It runs in the `aws-e2e` environment, which deploys from protected branches only, and its AWS role trusts that environment alone (`image/probe/iam/create-ci-role.sh`), so a fork's pull request never gets AWS credentials.

To change what a suite checks, change the script in `tools/e2e` and run the workflow by hand.

## The docs site

```sh
cargo install mdbook --version 0.5.4 --locked
mdbook serve docs/book --open
```

The site is published to GitHub Pages from `main` by `.github/workflows/docs.yml`.

## Pull requests

- `main` is protected: every change goes through a pull request. Wait for CI to pass before merging.
- Write commit messages and PR titles as [Conventional Commits](https://www.conventionalcommits.org) (`feat(ssh): ...`, `fix: ...`, `docs: ...`, `ci: ...`). release-plz builds the changelog from them.
- Keep code comments to the rule or invariant a reader needs. Longer reasoning belongs in the PR description or a design note.
- `unsafe` is forbidden in every crate except `lambox-bpf`.
- Anything that listens on a port binds to loopback unless it must be reachable from elsewhere.
