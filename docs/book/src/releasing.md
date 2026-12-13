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

## By hand

- Pushing a `v<version>` tag that matches the workspace version also releases, with generated notes.
- Running `release.yml` from the Actions tab builds and tests everything and publishes nothing.
- Running `image.yml` with a tag pushes that release's image again; without a tag it only builds.

## Artifacts

| Artifact | Where |
|---|---|
| `lbx-<target>.tar.gz` / `.zip` for six targets | The GitHub release |
| `lambox-init-aarch64-unknown-linux-musl.tar.gz` | The GitHub release |
| `SHA256SUMS`, `install.sh` | The GitHub release |
| `lambox-base` for arm64 and amd64 | `ghcr.io/bnusunny/lambox-base` |

Not done yet: signing and notarization of the binaries, and publishing the SDKs to crates.io, PyPI and npm.
