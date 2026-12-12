# Contributing

## Set up

You need `rustup` (the toolchain is pinned in `rust-toolchain.toml` and installs itself), Python 3.10 or later for the Python SDK and the probe driver, and Node.js 22 or later for the Node.js SDK. Cross builds for the guest use [`cargo-zigbuild`](https://github.com/rust-cross/cargo-zigbuild) with zig 0.14.

## The checks CI runs

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo xtask schema --check          # committed schemas match the protocol types
cargo xtask types --check           # the SDKs' generated types match the schemas
python3 docs/book/cli_reference.py --check   # the CLI reference matches lmv --help
```

SDK and probe tests run against a real `lmv-init` (or `lmv-probe`) built from the workspace:

```sh
cargo build -p lmv-init
(cd sdks/python && python3 -m venv .venv && .venv/bin/pip install -e '.[test]' && .venv/bin/python -m pytest)
(cd sdks/node && npm ci && npm test)

cargo build -p lmv-probe
(cd tools/probe-driver && python3 -m venv .venv && .venv/bin/pip install -e '.[test]' && .venv/bin/python -m pytest)
```

## Generated files

Do not edit these by hand; change the source and regenerate:

| File | Source | Command |
|---|---|---|
| `schema/*.schema.json` | `crates/lambda-microvm-proto` | `cargo xtask schema` |
| `sdks/python/src/lambda_microvms/_types.py`, `sdks/node/src/types.ts` | `schema/` | `cargo xtask types` |
| `docs/book/src/reference/cli.md` | `lmv --help` | `python3 docs/book/cli_reference.py` |
| `CHANGELOG.md` | commit messages | release-plz |

## Live tests

Platform behaviour is tested against real MicroVMs with the scripts in `tools/e2e`, for example `tools/e2e/cli-e2e.sh IMAGE` and `tools/e2e/image_probe.py`. They need an AWS account with Lambda MicroVMs and cost money. Record what they measure in `docs/design/PLATFORM-FINDINGS.md`.

`.github/workflows/e2e.yml` runs the CLI, Python, Node.js and `lmv image` suites nightly, and on demand from the Actions tab, in the project's test account:
- It builds `lmv-init`, `lmv-probe` and `lmv` from the commit, builds an image from them (`lmv-ci-e2e`), and runs the CLI, Python, Python asyncio and Node.js suites against it, one job after another. The `lmv image` suite, which builds its own images, runs beside them, and the two builds run side by side. A failing suite does not stop the others.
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
- `unsafe` is forbidden in every crate except `lmv-bpf`.
- Anything that listens on a port binds to loopback unless it must be reachable from elsewhere.
