#!/usr/bin/env bash
# Package the lmv-init smoke image (variants/init/Dockerfile) for both architectures:
# image/probe/dist/init-<arch>.zip holds the Dockerfile, lmv-init and lmv-probe.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
mkdir -p "$here/dist"

for pair in arm64:aarch64-unknown-linux-musl x86_64:x86_64-unknown-linux-musl; do
  arch=${pair%%:*}
  target=${pair##*:}
  cargo build --release -p lmv-init -p lmv-probe --target "$target" --manifest-path "$root/Cargo.toml"
  stage=$(mktemp -d)
  cp "$here/variants/init/Dockerfile" "$stage/Dockerfile"
  for bin in lmv-init lmv-probe; do
    binary="$root/target/$target/release/$bin"
    if [ "$(readelf -d "$binary" 2>/dev/null | grep -c NEEDED || true)" != "0" ] || readelf -l "$binary" | grep -q INTERP; then
      echo "error: $binary is not statically linked" >&2
      exit 1
    fi
    cp "$binary" "$stage/$bin"
    chmod 755 "$stage/$bin"
  done
  rm -f "$here/dist/init-$arch.zip"
  (cd "$stage" && zip -q -X "$here/dist/init-$arch.zip" Dockerfile lmv-init lmv-probe)
  rm -rf "$stage"
  echo "built $here/dist/init-$arch.zip"
done
