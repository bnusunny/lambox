# Names: standalone binary, config file, packages

Status: **renamed on 2026-12-12: the project, repository, crates and packages are `lambox`, and the CLI is `lbx` (section 10).** Sections 1 to 9 record the earlier `lmv` decisions and keep their names as written. `lmv` was approved by the owner on 2026-12-09, subject to AWS brand and legal review. **`lmv.toml` is DEFERRED: no config file in v1 (decision 2026-12-09, section 9).** The config-file rows below describe the design if one is added later. Remaining names in this file are still proposals.
Availability checks are limited to what I looked up this session. A 404 on a registry means "unused today", not "approved". Every name needs AWS brand and legal review before it is public.

## 1. Constraints

- The binary must read well outside SAM CLI (decision in research README §14), so no `sam` in its name.
- `microvm` is the binary of `microvms-cli` (crates.io, microvms-agentd) and `mvm` is the binary of `microvm-ctl` (PyPI). Do not reuse either.
- The PyPI and npm names `microvms` are taken by microvms-agentd.
- SAM CLI maps `sam microvm` to the standalone binary the same way `sam dev` maps to `ldk` today (hard-coded name, or `SAM_DEV_LDK`-style override). The command name and the binary name do not have to match.
- The config file name must not collide with agentd's `microvm.toml`.

## 2. Binary name

| Candidate | For | Against |
|---|---|---|
| **`lmv`** (recommended) | Three letters, easy to type for a command used in loops (`lmv exec`). Free on crates.io when checked | Not self-describing. "Lambda MicroVM" is only implied. Not checked for collisions with other tools (Homebrew, apt, winget) |
| `lambda-microvm` | Self-describing, free on crates.io when checked | Long to type. Ships as the library crate name too, which would confuse `cargo install` |
| `lmvm` | Short, free on crates.io when checked | Easy to mistype as `lmv` |
| `sam-microvm` | Matches a `sam-<name>` plugin convention | Ties the tool to SAM CLI, which §14 rules out |

Recommendation: binary **`lmv`**. SAM CLI's `sam microvm` launches `lmv`. If a long form is wanted for scripts, ship `lambda-microvm` as a second file that behaves identically (a copy, not a symlink, because of Windows).

## 3. Config file and other names (config-file rows deferred, see section 9)

| Thing | Proposal | Notes |
|---|---|---|
| Project config file | `lmv.toml` in the working directory, found by walking up to the filesystem root | Avoids `microvm.toml` |
| User config file | `~/.config/lmv/config.toml` (Linux), `~/Library/Application Support/lmv/config.toml` (macOS), `%APPDATA%\lmv\config.toml` (Windows) | Follow platform conventions |
| Override | `--config <path>` and `LMV_CONFIG` | |
| State directory (aliases, if added; no tokens since the daemon token was dropped on 2026-12-10) | `$LMV_STATE_DIR`, else `~/.local/state/lmv` (Linux), `~/Library/Application Support/lmv/state` (macOS), `%LOCALAPPDATA%\lmv\state` (Windows). Mode 0700, files 0600 | Replaces the `~/.microvm/runs` pattern |
| Environment prefix | `LMV_` (`LMV_CONFIG`, `LMV_STATE_DIR`, `LMV_OUTPUT_MODE`, `LMV_CONTEXT_FILE`) | `SAM_OUTPUT_MODE` and `SAM_CONTEXT_FILE` are also read, `LMV_*` wins on a conflict |
| samconfig section (SAM CLI owns it) | `[default.microvm_run.parameters]`, `[default.microvm_exec.parameters]`, one per command path | Comes from `SAM_COMMAND_PATH`. The plugin does not choose it |
| Daemon binary in the image | `/usr/local/bin/lmv-init` | |
| Base image repository | `<registry-alias>/lmv-base` | Alias unknown. Needs the publishing decision |
| Image environment prefix | `LMV_INIT_` (for example `LMV_INIT_PORT`, `LMV_INIT_DEFAULT_USER`) | Applied to the protocol draft (replaced `SAM_MICROVM_*`) |
| Protocol header | `X-Lmv-Proto` | Applied to the protocol draft (replaced `X-Sam-Proto`). The `lmv.token.<t>` subprotocol was never needed (T1) and went with the daemon token |

If `lmv.toml` is added later, its precedence (highest first) would be: flags, `LMV_*` environment, the context's samconfig section (when launched by SAM CLI or given `--context`), project `lmv.toml`, user config, built-in defaults.

## 4. Package names

| Package | Proposal | Checked this session |
|---|---|---|
| Rust CLI crate (installs `lmv`) | `lmv` | free on crates.io |
| Rust SDK crate | `lambda-microvm` | free on crates.io |
| Rust protocol crate | `lambda-microvm-proto` | not checked |
| Rust daemon crate (also built as an image, not a user install) | `lmv-init` | not checked |
| Python SDK | `lambda-microvms`, import `lambda_microvms` | free on PyPI |
| Node.js SDK | `lambda-microvms`, with a possible `@aws`-style scope | free on npm unscoped. Scope ownership not checked |

SDK names use `microvms` (plural) to match the service name and the AWS SDK package names (`aws-sdk-lambdamicrovms`, `@aws-sdk/client-lambda-microvms`).

## 5. Open points

- Brand and legal approval of `lmv`, and of the use of "Lambda MicroVM" in package names.
- Whether the standalone binary is published under an AWS organization on GitHub, which fixes the crate owners and the registry alias.
- Whether `lmv` collides with another tool on Homebrew, winget or Linux distributions. Not checked.
- If `lmv` is rejected, the second choice is `lambda-microvm` as the only name.

## 6. Daemon name (decided 2026-12-09)

The in-guest daemon is **`lmv-init`**, chosen by the owner. It replaces `lmv-agentd`, which was inherited from microvms-agentd and reads as an AI-agent runtime. `init` fits what it does: it is the container's main process, starts and supervises the app, reaps orphaned processes and forwards signals. It also serves the control API, which a classic init does not. It is not PID 1 of the VM, only of the container (not verified, see `TEST-PLAN.md` T8).

Resulting names: binary `/usr/local/bin/lmv-init`, crate `lmv-init`, environment prefix `LMV_INIT_`, base image repository `<registry-alias>/lmv-base`. The protocol header `X-Lmv-Proto` does not mention the daemon and is unchanged. The earlier `lmv-agentd` / `LMV_AGENTD_` names no longer appear in these documents, except where they describe the third-party microvms-agentd project.

## 7. Collision check: Homebrew and apt (2026-12-09)

What was checked and how:
- **Homebrew core formulae:** `formulae.brew.sh/api/formula/<name>.json` for `lmv`, `lambox`, `lbx`, `lmvctl`, `mvctl`, `lsbx`, `vmbox`, `lmicro`, `lmvm`, `lambda-microvm`. All 404. A known formula (`wget`) returned 200, so a 404 means "no formula by that name".
- **Homebrew casks:** `lmv`, `lambox`, `lbx` only. All 404.
- **Debian stable (trixie):** package-name search for `lmv` and (names containing) `lbx` and `lambox`. No results. File-name search (a package that installs a file with exactly this name) for `lmv`, `lambox`, `lbx`, `lmvctl`, `mvctl`, `lsbx`, `vmbox`, `lmicro`, `lmvm`. No results. A known file (`wget`) returned its package, so the search works.

What was not checked:
- A Homebrew formula that installs an executable with one of these names while being named differently (Homebrew exposes `executables` per formula, and I did not search the whole index).
- Casks for names other than `lmv`, `lambox`, `lbx`.
- Ubuntu (the search timed out), other distributions (Fedora, Arch, Alpine, nixpkgs), winget, Scoop, Chocolatey, snap, Flatpak.
- Debian package-name searches for names other than `lmv`, `lbx`, `lambox`.
- Common non-packaged tools and trademarks. A name with no package can still be taken by a well-known tool or a registered mark.

Result: no collision found for any candidate in the places checked. This does not distinguish between the candidates, so the choice rests on the other criteria in section 2.

## 8. Final decision (2026-12-09)

`lmv` stays as the binary name, after comparing `lambox`, `lbx`, `lmvctl`, `mvctl`, `lsbx`, `vmbox`, `lmicro` and `lmvm`. No Homebrew or Debian collision was found for any of them (section 7), so the choice rests on length and the link to Lambda MicroVMs. It is still subject to AWS brand and legal review before the first public release.

## 9. No config file in v1 (decision 2026-12-09)

`lmv` ships without `lmv.toml`, a user config file, `--config` or `LMV_CONFIG`. Settings come from:
- **Under SAM CLI or with `--context`:** the context file, including the command's samconfig section. `lmv` does not read any other config file in this mode.
- **Standalone:** flags, `LMV_*` environment variables, and the standard AWS configuration for region and profile.

Kept in v1: `LMV_STATE_DIR` (reserved for aliases; it holds no tokens), `LMV_OUTPUT_MODE`, `LMV_CONTEXT_FILE`. These are data and environment controls, not configuration.
`lmv` does not read `samconfig.toml` itself, so it stays independent of SAM CLI's file format.

Revisit when users ask for per-project defaults. An optional file can be added without breaking anything. The name `lmv.toml` stays reserved for that purpose, and the avoid-`microvm.toml` constraint still applies.

## 10. Renamed to lambox, CLI lbx (decision 2026-12-12)

The owner renamed the project to **`lambox`** and the CLI to **`lbx`**, both candidates from section 8, and chose to rename the protocol identifiers as well. This is a clean break: a client from this release does not speak to a daemon from v0.0.1, so images built with v0.0.1 need rebuilding.

| Thing | Was | Now |
|---|---|---|
| Repository, docs site | `bnusunny/lmv`, `bnusunny.github.io/lmv` | `bnusunny/lambox`, `bnusunny.github.io/lambox` |
| CLI binary and crate | `lmv` | `lbx` |
| Rust SDK crate | `lambda-microvm` | `lambox` |
| Rust protocol crate | `lambda-microvm-proto` | `lambox-proto` |
| Daemon crate and binary | `lmv-init`, `/usr/local/bin/lmv-init` | `lambox-init`, `/usr/local/bin/lambox-init` |
| Other crates | `lmv-bpf`, `lmv-plugin`, `lmv-probe`, `lmv-testkit` | `lambox-bpf`, `lambox-plugin`, `lambox-probe`, `lambox-testkit` |
| Python SDK | `lambda-microvms`, import `lambda_microvms` | `lambox`, import `lambox` |
| Node.js SDK | `lambda-microvms` | `lambox` |
| Environment prefix | `LMV_`, `LMV_INIT_` | `LAMBOX_`, `LAMBOX_INIT_` |
| Protocol header | `X-Lmv-Proto` | `X-Lambox-Proto` |
| Base image | `ghcr.io/bnusunny/lmv-base` | `ghcr.io/bnusunny/lambox-base` |
| In-guest paths | `/run/lmv`, `/sys/fs/cgroup/lmv` | `/run/lambox`, `/sys/fs/cgroup/lambox` |
| CLI exec ids | `lmv-<12 hex>` | `lbx-<12 hex>` |

Not renamed: resources that already exist in the test account, which the e2e IAM policy grants by name (the roles `lmv-ci-e2e` and `lmv-probe-*-role`, the bucket `lmv-probe-048972532408-us-west-2` with its `probe/lmv-images` prefix, and the test images `lmv-ci-*` and `lmv-image-probe*`), and the image, role and session names that the findings documents quote from past runs.
