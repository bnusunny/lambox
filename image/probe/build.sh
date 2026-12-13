#!/usr/bin/env bash
# Build the static lambox-probe binaries and package one image build context per architecture:
#   image/probe/dist/probe-arm64.zip   (Dockerfile + lambox-probe for aarch64)
#   image/probe/dist/probe-x86_64.zip  (Dockerfile + lambox-probe for x86_64)
# Each zip is what `aws lambda-microvms create-microvm-image --code-artifact uri=s3://...` takes.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
mkdir -p "$here/dist"

build() {
  local arch=$1 target=$2
  rustup target add "$target" >/dev/null
  cargo build --release -p lambox-probe --target "$target" --manifest-path "$root/Cargo.toml"

  local binary="$root/target/$target/release/lambox-probe"
  # A binary that needs a dynamic loader or shared libraries cannot run in the image.
  if [ "$(readelf -d "$binary" 2>/dev/null | grep -c NEEDED || true)" != "0" ] || readelf -l "$binary" | grep -q INTERP; then
    echo "error: $binary is not statically linked" >&2
    exit 1
  fi

  local stage
  stage=$(mktemp -d)
  cp "$here/Dockerfile" "$stage/Dockerfile"
  cp "$binary" "$stage/lambox-probe"
  chmod 755 "$stage/lambox-probe"
  rm -f "$here/dist/probe-$arch.zip"
  (cd "$stage" && zip -q -X "$here/dist/probe-$arch.zip" Dockerfile lambox-probe)
  rm -rf "$stage"
  echo "built $here/dist/probe-$arch.zip ($(wc -c <"$here/dist/probe-$arch.zip") bytes)"
}

build arm64 aarch64-unknown-linux-musl
build x86_64 x86_64-unknown-linux-musl
