# Install

## The installer

```sh
curl -sSfL https://github.com/bnusunny/lmv/releases/latest/download/install.sh | sh
```

The installer:
- picks the build for your OS and CPU: Linux (static, any distribution), macOS or Windows under Git Bash, on x86_64 or arm64;
- checks the archive against the release's `SHA256SUMS` and refuses it on a mismatch;
- installs `lmv` to `~/.local/bin` without root, and tells you when that directory is not on your `PATH`.

| Variable | Effect |
|---|---|
| `LMV_VERSION=v0.0.1` | Install that release instead of the latest. |
| `LMV_INSTALL_DIR=DIR` | Install into `DIR`. |

Check the install:

```sh
lmv --version
```

## From a release archive

Each [release](https://github.com/bnusunny/lmv/releases) carries an archive per platform: `lmv-<target>.tar.gz`, or `.zip` on Windows. Each holds the binary, the license and the README.

| Target | Platform |
|---|---|
| `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` | Linux, statically linked |
| `x86_64-apple-darwin`, `aarch64-apple-darwin` | macOS |
| `x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc` | Windows |

A release also carries `lmv-init-aarch64-unknown-linux-musl.tar.gz`, the guest daemon, for `lmv image build --lmv-init`. The binaries are not signed or notarized yet.

## From source

```sh
git clone https://github.com/bnusunny/lmv
cd lmv
cargo install --path crates/lmv --locked
```

The Rust toolchain is pinned in `rust-toolchain.toml`, and `rustup` installs it on first use.

## AWS setup

lmv reads credentials and the region from the usual AWS configuration: environment variables, `~/.aws/config` and `~/.aws/credentials`, SSO. `--profile` and `--region` choose explicitly. You need permission for the Lambda MicroVMs API calls you make, and `CreateMicrovmAuthToken` on a VM to reach its daemon.
