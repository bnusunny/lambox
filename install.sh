#!/bin/sh
# Installs the lbx CLI from its GitHub release:
#
#   curl -sSfL https://github.com/bnusunny/lambox/releases/latest/download/install.sh | sh
#
# Settings, all optional:
#   LAMBOX_VERSION      a release tag, for example v0.1.0 (default: the latest release)
#   LAMBOX_INSTALL_DIR  where lbx goes (default: $HOME/.local/bin)
#   LAMBOX_BASE_URL     where the release files are (default: the GitHub release)
#
# It downloads the archive for this OS and CPU, checks it against the release's SHA256SUMS,
# and installs the binary. It needs no root and changes nothing outside LAMBOX_INSTALL_DIR.
set -eu

repo=bnusunny/lambox

say() { printf 'lambox-install: %s\n' "$*" >&2; }
fail() { say "$*"; exit 1; }

case "$(uname -s)" in
  Linux) os=unknown-linux-musl ;;
  Darwin) os=apple-darwin ;;
  MINGW* | MSYS* | CYGWIN*) os=pc-windows-msvc ;;
  *) fail "unsupported OS $(uname -s); download a binary from https://github.com/$repo/releases" ;;
esac
case "$(uname -m)" in
  x86_64 | amd64) arch=x86_64 ;;
  arm64 | aarch64) arch=aarch64 ;;
  *) fail "unsupported CPU $(uname -m)" ;;
esac
# A shell running under Rosetta reports x86_64 on an Apple silicon Mac.
if [ "$os" = apple-darwin ] && [ "$arch" = x86_64 ] &&
  [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = 1 ]; then
  arch=aarch64
fi
target="$arch-$os"

if [ "$os" = pc-windows-msvc ]; then
  archive="lbx-$target.zip" exe=lbx.exe
else
  archive="lbx-$target.tar.gz" exe=lbx
fi

version="${LAMBOX_VERSION:-latest}"
if [ -n "${LAMBOX_BASE_URL:-}" ]; then
  base="$LAMBOX_BASE_URL"
elif [ "$version" = latest ]; then
  base="https://github.com/$repo/releases/latest/download"
else
  base="https://github.com/$repo/releases/download/$version"
fi
dir="${LAMBOX_INSTALL_DIR:-$HOME/.local/bin}"

fetch() {
  if command -v curl > /dev/null 2>&1; then
    curl -sSfL --retry 3 -o "$2" "$1"
  elif command -v wget > /dev/null 2>&1; then
    wget -q -O "$2" "$1"
  else
    fail "curl or wget is needed"
  fi
}

sha256() {
  if command -v sha256sum > /dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  elif command -v shasum > /dev/null 2>&1; then
    shasum -a 256 "$1" | cut -d' ' -f1
  else
    fail "sha256sum or shasum is needed to check the download"
  fi
}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

say "downloading $archive ($version)"
fetch "$base/$archive" "$tmp/$archive" || fail "cannot download $base/$archive"
fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || fail "cannot download $base/SHA256SUMS"
want=$(awk -v f="$archive" '$2 == f || $2 == "*" f { print $1 }' "$tmp/SHA256SUMS")
[ -n "$want" ] || fail "SHA256SUMS has no entry for $archive"
got=$(sha256 "$tmp/$archive")
[ "$got" = "$want" ] || fail "checksum mismatch for $archive (expected $want, got $got); not installing"

case "$archive" in
  *.zip) (cd "$tmp" && unzip -q "$archive" "$exe") || fail "cannot unpack $archive (unzip is needed)" ;;
  *) tar -xzf "$tmp/$archive" -C "$tmp" "$exe" || fail "cannot unpack $archive" ;;
esac

mkdir -p "$dir"
# Replace the binary in one step, so a running lbx is never half-written.
cp "$tmp/$exe" "$dir/.$exe.new"
chmod 755 "$dir/.$exe.new"
mv -f "$dir/.$exe.new" "$dir/$exe"

say "installed $("$dir/$exe" --version 2>/dev/null || echo lbx) to $dir/$exe"
case ":$PATH:" in
  *":$dir:"*) ;;
  *) say "$dir is not on your PATH; add it, for example: export PATH=\"$dir:\$PATH\"" ;;
esac
