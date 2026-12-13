#!/usr/bin/env bash
# Package the probe with each Dockerfile in variants/ as a build context, for both
# architectures: image/probe/dist/<variant>-<arch>.zip. Run build.sh first, which builds
# the static binaries.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
mkdir -p "$here/dist"

for dockerfile in "$here"/variants/Dockerfile.*; do
  variant=${dockerfile##*/Dockerfile.}
  for pair in arm64:aarch64-unknown-linux-musl x86_64:x86_64-unknown-linux-musl; do
    arch=${pair%%:*}
    target=${pair##*:}
    binary="$root/target/$target/release/lambox-probe"
    [ -f "$binary" ] || { echo "error: $binary is missing, run build.sh first" >&2; exit 1; }
    stage=$(mktemp -d)
    cp "$dockerfile" "$stage/Dockerfile"
    cp "$binary" "$stage/lambox-probe"
    chmod 755 "$stage/lambox-probe"
    rm -f "$here/dist/$variant-$arch.zip"
    (cd "$stage" && zip -q -X "$here/dist/$variant-$arch.zip" Dockerfile lambox-probe)
    rm -rf "$stage"
    echo "built $here/dist/$variant-$arch.zip"
  done
done
