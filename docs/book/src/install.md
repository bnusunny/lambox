# Install

## The installer

```sh
curl -sSfL https://github.com/bnusunny/lambox/releases/latest/download/install.sh | sh
```

The installer:
- picks the build for your OS and CPU: Linux (static, any distribution), macOS or Windows under Git Bash, on x86_64 or arm64;
- checks the archive against the release's `SHA256SUMS` and refuses it on a mismatch;
- installs `lbx` to `~/.local/bin` without root, and tells you when that directory is not on your `PATH`.

| Variable | Effect |
|---|---|
| `LAMBOX_VERSION=v0.1.0` | Install that release instead of the latest. |
| `LAMBOX_INSTALL_DIR=DIR` | Install into `DIR`. |

Check the install:

```sh
lbx --version
```

## From a release archive

Each [release](https://github.com/bnusunny/lambox/releases) carries an archive per platform: `lbx-<target>.tar.gz`, or `.zip` on Windows. Each holds the binary, the license and the README.

| Target | Platform |
|---|---|
| `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` | Linux, statically linked |
| `x86_64-apple-darwin`, `aarch64-apple-darwin` | macOS |
| `x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc` | Windows |

A release also carries `lambox-init-aarch64-unknown-linux-musl.tar.gz` and `lambox-init-x86_64-unknown-linux-musl.tar.gz`, the guest daemon, for both architectures. `lbx image build --lambox-init` currently accepts only the aarch64 one (a known limit, to be lifted). The binaries are not signed or notarized yet.

## From source

```sh
git clone https://github.com/bnusunny/lambox
cd lambox
cargo install --path crates/lbx --locked
```

The Rust toolchain is pinned in `rust-toolchain.toml`, and `rustup` installs it on first use.

## AWS setup

lbx reads credentials and the region from the usual AWS configuration: environment variables, `~/.aws/config` and `~/.aws/credentials`, SSO. `--profile` and `--region` choose explicitly. You need permission for the Lambda MicroVMs API calls you make, and `CreateMicrovmAuthToken` on a VM to reach its daemon.
