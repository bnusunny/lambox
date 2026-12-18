# Releasing

Releases are driven by [release-plz](https://release-plz.dev), configured in `release-plz.toml`.

1. Every push to `main` updates a release PR. It bumps `[workspace.package].version` in `Cargo.toml` and adds the commits since the last `v*` tag to `CHANGELOG.md`. The `release-pr` job then commits `tools/versions.py --write` to the PR branch, which brings the Python and Node SDK versions and the Node lock file to the same version. It pushes nothing when they already match.
2. You review the PR (edit `CHANGELOG.md` if you want hand-written notes) and merge it. That tags `v<version>` and creates a draft GitHub release with the changelog.
3. The same workflow runs `release.yml` for the tag. It builds `lbx` for the six targets, checks that the Linux binaries are static, tests the installer against the new archives, attaches everything to the draft and publishes it.
4. `image.yml` builds and pushes `ghcr.io/bnusunny/lambox-base` for the tag, then `ghcr.io/bnusunny/lambox-home` on top of that exact base, with the same tags.
5. When the binaries are attached, the `sdks` job starts `publish-sdks.yml` for the tag (`gh workflow run`, `dry_run` off). Its `build` job runs unattended. The `crates-io`, `pypi` and `npm` jobs each wait for your approval in the Actions run; approve the three and the release is done.

Still manual: merging the release PR, the three approvals, creating the GitHub App for release PR CI below, and the one-time registry setup further down.

### CI on the release PR

A push or PR made with the default `GITHUB_TOKEN` starts no workflows, so the release PR and the version-sync commit get no CI. The `release-pr` job therefore uses a GitHub App installation token when the repository variable `RELEASE_APP_CLIENT_ID` is set, limited to this repository with `contents` and `pull-requests` write. Without the variable it falls back to `GITHUB_TOKEN`: the release PR still works, but its required checks never run, so push an empty commit or close and reopen the PR yourself to get them. The `release`, `binaries` and `sdks` jobs keep `GITHUB_TOKEN` on purpose. A tag it pushes starts no workflow, so the binaries are built once, by the `binaries` job, and `gh workflow run` may start a `workflow_dispatch` run with it.

One-time app setup, as the repository owner (steps follow GitHub's [registering a GitHub App](https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/registering-a-github-app), [installing your own GitHub App](https://docs.github.com/en/apps/using-github-apps/installing-your-own-github-app) and [using an app in a workflow](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/making-authenticated-api-requests-with-a-github-app-in-a-github-actions-workflow)):

1. Under the `bnusunny` account, open Settings, Developer settings, GitHub Apps, and click New GitHub App.
2. Give it a name (for example `lambox-release`) and a homepage URL (the repository URL works). Clear **Active** under Webhook, so there is no webhook. Under "Where can this GitHub App be installed?" choose **Only on this account**.
3. Under Repository permissions set **Contents** to Read and write and **Pull requests** to Read and write. Leave everything else at No access. Click Create GitHub App.
4. On the app's settings page, under Private keys, click Generate a private key. The browser downloads a `.pem` file.
5. Click Install App, then Install next to `bnusunny`, choose **Only select repositories**, select `lambox` only, and click Install.
6. In the repository, open Settings, Secrets and variables, Actions. Add the repository variable `RELEASE_APP_CLIENT_ID` with the app's **Client ID**, shown on its settings page (this is not the numeric App ID). Add the repository secret `RELEASE_APP_PRIVATE_KEY` with the whole contents of the `.pem` file, including the BEGIN and END lines. Delete the downloaded file.

The next push to `main` then opens or updates the release PR as the app, and its checks run. To rotate the key, generate a new one, replace the secret and delete the old key on the app's settings page.

The sync commit cannot loop: `release-plz.yml` runs on pushes to `main` only, and the commit goes to the release branch. After the merge the `release-pr` job finds nothing to release and does nothing.

### Why `publish-sdks.yml` is started with `gh workflow run`

PyPI, crates.io and npm trusted publishers match the top-level workflow file. PyPI documents that [reusable workflows cannot be the workflow in a trusted publisher](https://docs.pypi.org/trusted-publishers/troubleshooting/#reusable-workflows-on-github): when `release-plz.yml` calls `publish-sdks.yml` with `uses:`, the OIDC token names `release-plz.yml`, and a publisher registered for `publish-sdks.yml` is refused. A `workflow_dispatch` run is its own top-level run, so the publishers, environments and approvals stay as registered. `GITHUB_TOKEN` is allowed to start a `workflow_dispatch` run. The cost is that a failure of the publish run does not show on the release-plz run; watch the Actions tab. A failed publish run can be re-run: each job skips a version the registry already has.

## Versions

- All crates share the workspace version, and only `lbx` is tagged. A change in `lbx` or in a crate it ships (`lambox`, `lambox-proto`, `lambox-init`, `lambox-plugin`) produces a release.
- Commit messages follow [Conventional Commits](https://www.conventionalcommits.org): `feat:` and `fix:` sort the changelog, and `!` marks a breaking change.
- Under Cargo's rules for 0.x versions, every release is a patch until 0.1, and after that only a breaking change bumps the minor version. To choose a version yourself, commit it to `[workspace.package]` and the release PR follows it.

## Publishing the SDKs

`.github/workflows/publish-sdks.yml` publishes the Rust crates `lambox-proto` and `lambox` to crates.io, the Python package `lambox` to PyPI and the Node.js package `lambox` to npm. It needs one-time setup by the repository owner, described below.

The version in `[workspace.package]` is the single source of truth. `tools/versions.py` (run by `make check`, so by CI) fails when `sdks/python/pyproject.toml`, `sdks/node/package.json`, its lock file or the `version` next to the `lambox` and `lambox-proto` path dependencies in `Cargo.toml` differ from it. release-plz bumps only `Cargo.toml`, so the `release-pr` job runs `python3 tools/versions.py --write` and commits the result to the release PR. Run it yourself if that job fails.

The workflow:

- Runs when `release-plz.yml` starts it for the release tag, on a published GitHub release, or by hand from the Actions tab (set `tag` and run it from that tag to publish; a by-hand run defaults to a dry run).
- Starts with a `build` job that has no credentials. It checks that the tag and every version agree, runs `cargo publish --dry-run`, builds the Python sdist and wheel, runs `twine check` and installs the wheel, packs the npm tarball and installs it on Node 22. A dry run stops here.
- Then runs `crates-io`, `pypi` and `npm` jobs, each in the GitHub environment of the same name, each the only job with `id-token: write`. Each skips a version the registry already has, so a failed run can be re-run. Within `crates-io`, `lambox-proto` is published before `lambox`.

A release that `release.yml` publishes with the workflow's own `GITHUB_TOKEN` does not trigger `release` events, which is why `release-plz.yml` starts `publish-sdks.yml` itself. For a release made by pushing a tag by hand, run it from the Actions tab (Run workflow from the tag, `tag` set, `dry_run` off).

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
- Running `image.yml` with a tag pushes that release's images again (`gh workflow run image.yml --ref main -f tag=v<version>`; the tag must equal the workspace version at that tag). It rebuilds `lambox-base` too, and moves `latest` and the major tag to that release. Without a tag it builds both images and pushes nothing, so a broken Dockerfile fails the run. A pull request that changes `image/base`, `image/home` or `image.yml` runs it this way.

## Artifacts

| Artifact | Where |
|---|---|
| `lbx-<target>.tar.gz` / `.zip` for six targets | The GitHub release |
| `lambox-init-<linux-target>.tar.gz` for aarch64 and x86_64 | The GitHub release |
| `SHA256SUMS`, `install.sh` | The GitHub release |
| `lambox-base` for arm64 and amd64 | `ghcr.io/bnusunny/lambox-base` |
| `lambox-home` for arm64 and amd64 | `ghcr.io/bnusunny/lambox-home` |

A new ghcr package starts private. After the first push, make `lambox-home` public in its package settings and link it to the repository.

Not done yet: signing and notarization of the binaries.
