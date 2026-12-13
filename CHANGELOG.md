# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.2](https://github.com/bnusunny/lmv/compare/v0.0.1...v0.0.2) - 2026-12-13

### Added

- start and stream an exec over one WebSocket
- *(cli)* lmv run --execution-role

### Fixed

- *(cli)* report a failed start, not the stdin send it broke
- refuse an inactive image version before RunMicrovm, and report the execution role
- *(sdk)* retry the endpoint's rate limit and stalled attempts

### Other

- add an mdBook documentation site published to GitHub Pages

## [0.0.1](https://github.com/bnusunny/lmv/releases/tag/v0.0.1) - 2026-12-12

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
