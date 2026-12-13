#!/usr/bin/env bash
# Package the lambox-init smoke image (variants/init/Dockerfile) for both architectures:
# image/probe/dist/init-<arch>.zip holds the Dockerfile, lambox-init and lambox-probe.
# LAMBOX_INIT_VARIANT=priv packages variants/priv instead, as priv-<arch>.zip.
# LAMBOX_INIT_ARCHES="arm64" limits the architectures.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
variant=${LAMBOX_INIT_VARIANT:-init}
[ -f "$here/variants/$variant/Dockerfile" ] || { echo "error: no variants/$variant/Dockerfile" >&2; exit 2; }
mkdir -p "$here/dist"

for pair in arm64:aarch64-unknown-linux-musl x86_64:x86_64-unknown-linux-musl; do
  arch=${pair%%:*}
  target=${pair##*:}
  case " ${LAMBOX_INIT_ARCHES:-arm64 x86_64} " in *" $arch "*) ;; *) continue ;; esac
  # lambox-init uses the AWS SDK, whose TLS crypto (aws-lc-rs) compiles C. zig is the C cross
  # compiler for the musl targets (cargo install cargo-zigbuild, and zig on PATH).
  if ! command -v cargo-zigbuild >/dev/null; then
    echo "error: cargo-zigbuild is needed to build lambox-init for $target" >&2
    exit 1
  fi
  cargo zigbuild --release -p lambox-init -p lambox-probe --target "$target" --manifest-path "$root/Cargo.toml"
  stage=$(mktemp -d)
  # The variant's whole directory is the build context: its Dockerfile and any sources it uses.
  cp "$here/variants/$variant/"* "$stage/"
  for bin in lambox-init lambox-probe; do
    binary="$root/target/$target/release/$bin"
    if [ "$(readelf -d "$binary" 2>/dev/null | grep -c NEEDED || true)" != "0" ] || readelf -l "$binary" | grep -q INTERP; then
      echo "error: $binary is not statically linked" >&2
      exit 1
    fi
    cp "$binary" "$stage/$bin"
    chmod 755 "$stage/$bin"
  done
  rm -f "$here/dist/$variant-$arch.zip"
  (cd "$stage" && zip -q -X "$here/dist/$variant-$arch.zip" ./*)
  rm -rf "$stage"
  echo "built $here/dist/$variant-$arch.zip"
done
