# Releasing

Releases are driven by [release-plz](https://release-plz.dev), configured in `release-plz.toml`.

1. Every push to `main` updates a release PR. It bumps `[workspace.package].version` in `Cargo.toml` and adds the commits since the last `v*` tag to `CHANGELOG.md`.
2. Merging the release PR tags `v<version>` and creates a draft GitHub release with the changelog.
3. The same workflow runs `release.yml` for the tag. It builds `lbx` for the six targets, checks that the Linux binaries are static, tests the installer against the new archives, attaches everything to the draft and publishes it.
4. `image.yml` then builds and pushes `ghcr.io/bnusunny/lambox-base` for the tag.

## Versions

- All crates share the workspace version, and only `lbx` is tagged. A change in `lbx` or in a crate it ships (`lambox`, `lambox-proto`, `lambox-init`, `lambox-plugin`) produces a release.
- Commit messages follow [Conventional Commits](https://www.conventionalcommits.org): `feat:` and `fix:` sort the changelog, and `!` marks a breaking change.
- Under Cargo's rules for 0.x versions, every release is a patch until 0.1, and after that only a breaking change bumps the minor version. To choose a version yourself, commit it to `[workspace.package]` and the release PR follows it.

## Publishing the SDKs

`.github/workflows/publish-sdks.yml` publishes the Rust crates `lambox-proto` and `lambox` to crates.io, the Python package `lambox` to PyPI and the Node.js package `lambox` to npm. It needs one-time setup by the repository owner, described below.

The version in `[workspace.package]` is the single source of truth. `tools/versions.py` (run by `make check`, so by CI) fails when `sdks/python/pyproject.toml`, `sdks/node/package.json`, its lock file or the `version` next to the `lambox` and `lambox-proto` path dependencies in `Cargo.toml` differ from it. release-plz bumps only `Cargo.toml`, so run `python3 tools/versions.py --write` and commit the result to the release PR.

The workflow:

- Runs on a published GitHub release, for the release's tag, or by hand from the Actions tab. A by-hand run defaults to a dry run.
- Starts with a `build` job that has no credentials. It checks that the tag and every version agree, runs `cargo publish --dry-run`, builds the Python sdist and wheel, runs `twine check` and installs the wheel, packs the npm tarball and installs it on Node 22. A dry run stops here.
- Then runs `crates-io`, `pypi` and `npm` jobs, each in the GitHub environment of the same name, each the only job with `id-token: write`. Each skips a version the registry already has, so a failed run can be re-run. Within `crates-io`, `lambox-proto` is published before `lambox`.

A release that `release.yml` publishes with the workflow's own `GITHUB_TOKEN` does not trigger `release` events. Until `release.yml` calls `publish-sdks.yml`, start it from the Actions tab (Run workflow, `dry_run` off) after the release is published.

### One-time setup (owner)

Nothing here is done by the workflows or by an agent. Publishing is irreversible, and a name cannot be reserved with a placeholder here: the first real release takes the name.

1. **GitHub environments.** In Settings, Environments, create `crates-io`, `pypi` and `npm`. Add yourself as a required reviewer on each and restrict deployment to the `main` branch and `v*` tags.
2. **crates.io.**
   - Sign in at crates.io with GitHub and verify your email address.
   - Create an API token (Account Settings, API Tokens) with the `publish-new` and `publish-update` scopes and a short expiry. A crate scope is not possible before the crate exists. Store it as the secret `CARGO_REGISTRY_TOKEN` in the `crates-io` environment.
   - After the first release, open each crate's Settings, Trusted Publishing, and add a GitHub publisher: owner `bnusunny`, repository `lambox`, workflow `publish-sdks.yml`, environment `crates-io`. Then delete `CARGO_REGISTRY_TOKEN`; the workflow switches to `rust-lang/crates-io-auth-action` by itself when the secret is absent.
3. **PyPI.**
   - Create an account at pypi.org with two-factor authentication.
   - At pypi.org/manage/account/publishing, add a pending trusted publisher: project name `lambox`, owner `bnusunny`, repository `lambox`, workflow `publish-sdks.yml`, environment `pypi`. The first upload creates the project. No token is needed.
4. **npm.**
   - Create an account at npmjs.com with two-factor authentication. The package is unscoped (`lambox`), so no organization is needed; create one only to publish under a scope.
   - Create a granular access token (read and write, package `lambox` once it exists; for the first release, all packages with a short expiry) and store it as the secret `NPM_TOKEN` in the `npm` environment. A trusted publisher can only be added to a package that exists.
   - After the first release, open the package's Settings, Trusted Publisher, and add GitHub Actions: organization or user `bnusunny`, repository `lambox`, workflow filename `publish-sdks.yml`, environment `npm`. Then delete `NPM_TOKEN`.
5. **First release.** Run `publish-sdks.yml` by hand with `dry_run` on, read the log, then publish a release (or run it with `dry_run` off).

## By hand

- Pushing a `v<version>` tag that matches the workspace version also releases, with generated notes.
- Running `release.yml` from the Actions tab builds and tests everything and publishes nothing.
- Running `image.yml` with a tag pushes that release's image again; without a tag it only builds.

## Artifacts

| Artifact | Where |
|---|---|
| `lbx-<target>.tar.gz` / `.zip` for six targets | The GitHub release |
| `lambox-init-<linux-target>.tar.gz` for aarch64 and x86_64 | The GitHub release |
| `SHA256SUMS`, `install.sh` | The GitHub release |
| `lambox-base` for arm64 and amd64 | `ghcr.io/bnusunny/lambox-base` |

Not done yet: signing and notarization of the binaries.
