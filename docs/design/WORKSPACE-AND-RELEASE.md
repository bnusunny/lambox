# Rust workspace layout and release plan

Status: draft for review, 2026-12-09. Nothing is built.
Names follow `NAMING.md` (`lmv`, `lambda-microvm`, `lmv-init`). They are proposals.
Assumption (2026-12-09): the MicroVMs team will not ship native exec and file APIs soon, so the daemon is the plan, not a fallback. If they later do, see section 6 for what can be dropped.

## 1. Workspace layout

One repository, one Cargo workspace, with two non-Rust SDK packages beside it.

```
lmv/
  Cargo.toml                    workspace, shared lints, shared dependency versions
  rust-toolchain.toml           pinned toolchain
  deny.toml                     cargo-deny policy (licences, advisories, bans)
  crates/
    lambda-microvm-proto/       Protocol types, error codes, version constants. No I/O.
                                Derives JSON Schema (schemars). Generates schema/*.json.
    lambda-microvm/             The Rust SDK (public API).
                                - control plane over aws-sdk-lambdamicrovms
                                - daemon client (HTTP + WebSocket), token refresh, retry, offsets
                                - state store (token and alias files), behind a feature
    lmv-init/                 The in-guest daemon (binary). Exec, files, tunnel, hooks.
                                Targets aarch64 and x86_64 linux-musl, static.
    lmv-plugin/                 Plugin side of SAM CLI's contract: manifest, context parse and
                                validate, NDJSON events. Small. Shared with ldk if it can be factored.
    lmv/                        The CLI (binary `lmv`): clap commands, config, plugin and
                                standalone modes, terminal handling, local port-forward listener.
    lmv-probe/                  Throwaway test server for the live platform tests (built, not shipped).
    lmv-testkit/                Conformance runner. Loads schema/vectors, starts a local daemon,
                                drives any SDK through a small harness protocol.
  sdks/
    python/                     Pure Python package `lambda-microvms`. Sync and asyncio.
    node/                       Pure TypeScript package `lambda-microvms`.
  schema/
    *.schema.json               Generated from the Rust types, committed, checked in CI.
    vectors/                    Language-neutral conformance vectors (JSON).
  image/
    Dockerfile                  The published base image (see section 4).
  docs/
    PROTOCOL.md                 From design/sam-microvm-agent/PROTOCOL-DRAFT.md.
    SECURITY.md, THREAT-MODEL.md, STABILITY.md
  xtask/                        `cargo xtask schema [--check]` (built). Type generation and release steps come later.
  tools/probe-driver/           Python driver for lmv-probe (built). See TEST-PLAN.md.
```

Notes:
- `lambda-microvm-proto` is the only crate every other Rust crate depends on. Dependency direction: `proto` <- `lambda-microvm` <- `lmv`; `proto` <- `lmv-init`; `lmv-plugin` <- `lmv`. The daemon does not depend on the SDK, and the SDK does not depend on the daemon, so the daemon can stay small.
- The CLI never calls SAM CLI. Plugin mode only reads a context file and environment variables (research README §14).
- No protobuf and no `protoc`. This avoids the toolchain gap on the Cloud Desktop (protoc is not installed there).
- Python and Node types are generated from `schema/*.schema.json`, never hand-written. `xtask` regenerates them, CI fails on drift.
- A separate `lmv-state` crate is not proposed. The state file format is part of the protocol docs and each SDK implements it, with the Rust implementation inside `lambda-microvm` behind a feature.

### Build choices
- Edition and MSRV: pick one stable toolchain, pin it, and bump deliberately. No nightly.
- `unsafe_code` is forbidden in every crate except the small module in `lmv-init` that needs system calls, and that module has its own review.
- Daemon release profile: LTO, strip, `panic = "unwind"` (not abort), because a request-handling panic must be caught per task and must never exit the daemon, since the platform terminates the VM when the main process exits.
- Daemon libraries: an async runtime, an HTTP/WebSocket server, `rustix` or equivalent for process, namespace and `*at` file work. Keep the dependency set small and audited.
- CLI libraries: `clap`, `aws-sdk-lambdamicrovms`, `aws-config`, a TLS stack with the platform verifier, a terminal crate for raw mode that works on Windows.
- Cross-compilation for the daemon: static musl for `aarch64` and `x86_64`. Use a pinned cross toolchain image.

### Internal build system
Open: whether this repository is built with Cargo only (public GitHub, CI there) or also through an internal build system. A public repository is assumed in this plan. If an internal build is required, the dependency set is limited to what the internal mirror carries.

## 2. Versioning and compatibility

| Unit | Version scheme | Compatibility rule |
|---|---|---|
| Protocol | Integer `proto` (starts at 1) | Within a major, only additive changes. A new major runs alongside the old one for the deprecation window |
| CLI `lmv`, Rust SDK `lambda-microvm`, `lmv-init` | One workspace version (semver) | CLI and SDK declare the `proto` range they speak. The daemon reports its `proto` in `/v1/health` |
| Base image | Same version as the daemon it contains, plus a rebuild suffix rule (below) | Any image whose `proto` is in the client's range works |
| Python and Node SDKs | Own semver | Each declares the `proto` range it speaks. Released independently, tested against the same conformance vectors |
| Plugin context schema | SAM CLI's schema number | `lmv --plugin-manifest` prints the range it reads |

A client that meets a daemon outside its range stops and says which side to update (the same message form SAM CLI's launcher uses).

Deprecation: a protocol major stays supported for at least 12 months after its successor ships (proposed, not agreed). A deprecated daemon tag gets a warning from the CLI and SDKs.

## 3. Test strategy

| Layer | What | Where it runs |
|---|---|---|
| Unit and property tests | Frame parsing, offsets and ring buffer, tar extraction rules, token hashing and comparison, config precedence | Every PR |
| Conformance | schema vectors against each of the three SDKs and the CLI, with a real `lmv-init` running locally (no platform proxy) | Every PR |
| Compatibility matrix | Current CLI and SDKs against the previous daemon tag, and the previous CLI against the current daemon | Every PR on the release branch |
| Fuzzing | Frame parser, JSON request parsing, tar extraction, WebSocket close paths | Short run on every PR, long run nightly |
| Platform tests | Real MicroVMs in a dedicated test account: build the base image, run, exec, cp, tunnel, suspend and resume, token refresh, quota throttling, hook ownership | Nightly and before release. Costs money and needs a quota. Not on every PR |
| Cross-platform CLI | `connect` and `port-forward` on macOS, Linux and Windows | Release branch |
| Plugin contract | A context SAM CLI really wrote, plus a hand-written context, parsed and validated | Every PR |

The platform tests are also where the untested assumptions in the protocol draft (T1, T2, the `COPY --from` question, multi-arch manifests) get answered before the design is final.

## 4. The base image

Contents: `FROM public.ecr.aws/lambda/microvms:al2023-minimal`, then `lmv-init` and a minimal supporting file set (an empty hooks directory, a record of the image's default exec user). `ENTRYPOINT ["/usr/local/bin/lmv-init", "--"]`, with the customer supplying `CMD`.

Requirements from the platform: gzip layers (zstd is not supported), the same CPU architecture as the MicroVM image, snapshot compatible, reachable from the build infrastructure.

Build and publish:
1. Build the daemon for both architectures.
2. Build a multi-arch image with gzip layers and verify the compression of every layer in CI.
3. Push to the public registry repository with immutable tags `X.Y.Z`, plus moving tags `X.Y` and `X`.
4. Record the digest in the release notes, sign the image and attach an SBOM and build provenance.
5. Smoke test: build a MicroVM image `FROM` the new tag in the test account and run `exec` against it.

Rebuilds without a code change (a new Amazon Linux 2023 base, a vulnerability fix in a layer): bump the patch version. Immutable tags and digest pinning then work without a special case. A weekly job checks the upstream base for changes and opens the release.

Customers pin by digest in the generated Dockerfile. Customers in private or restricted networks mirror the image into their own ECR and grant their build role the ECR read actions.

## 5. Release plan

### Release units and channels
| Unit | First release | Later |
|---|---|---|
| CLI binaries (macOS arm64 and x86_64, Linux arm64 and x86_64 static, Windows x86_64) | Release page with checksums and signatures, `cargo install lmv` | Homebrew tap, `cargo binstall` metadata, winget or scoop, Windows arm64 |
| Rust SDK `lambda-microvm` | crates.io | |
| Python SDK `lambda-microvms` | PyPI (pure wheel plus sdist) | |
| Node SDK `lambda-microvms` | npm (ESM and CJS, bundled types) | |
| Base image | Public registry repository | Mirrors in other registries if asked |

### Signing and supply chain
- Sigstore keyless signing for binaries and the image, with checksums published beside them. macOS binaries are notarized and Windows binaries signed (who holds those certificates is open).
- `cargo-deny` and an advisory check in CI. Lock files committed. Reproducible builds as a goal for the daemon and image.
- A vulnerability reporting address and a response owner before the first public release. The image runs as root in customer VMs and many customers will depend on it, so its response time target must be written down.

### Pipeline
1. PR checks: format, lints, unit and property tests, schema drift, conformance, short fuzz, licence and advisory checks.
2. Release branch: compatibility matrix, cross-platform CLI tests, platform tests in the test account.
3. Tag: build matrix, sign, publish crates, wheels and npm package, push the image, publish release notes with digests.
4. After release: smoke-install each channel on a clean machine, and verify the published image from a clean account.

## 6. Milestones (order, not dates)

| | Content | Depends on |
|---|---|---|
| M0 | Decision on `lmv` naming, and an optional courtesy ask to the MicroVMs team (does not block anything) | Brand review |
| M1 | Protocol freeze for v1, `lambda-microvm-proto`, `lmv-init`, the Rust SDK, conformance vectors, local test loop | M0 naming only |
| M2 | `lmv` CLI: `run`, `list`, `get`, `suspend`, `resume`, `terminate`, `token`, `call`, `exec`, `cp`, `port-forward`, `connect`, standalone and plugin modes, base image published to a test registry | M1 |
| M3 | Python and Node SDKs passing the same vectors, token store format shared by all three | M1 |
| M4 | SAM CLI side: `sam microvm` launch, the `microvm_images` context addition, `sam build` Dockerfile validation | M2, plugin system discovery (or the `PATH` approach) |
| M5 | Security review, threat model, platform tests green on a schedule, public release of all units | M2 to M4 |

If the platform later adds exec and files, `lmv` and the SDKs call them, and `lmv-init` and the image become optional. Keep the protocol stable for existing users through its deprecation window.

## 7. Open points

- Public GitHub only, or an internal build as well.
- The owner of the Rust code, the on-call and vulnerability response for the image and daemon.
- Who holds signing keys and certificates.
- Whether `lmv-plugin` is extracted from `ldk`'s `plugin.rs` (I did not read it) or written fresh and later shared.
- Minimum supported versions: Python, Node.js, Rust toolchain, and the `boto3` floor for the Python SDK.
- Where the public registry repository lives and who owns the alias.
