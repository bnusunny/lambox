#!/usr/bin/env bash
# Builds the lambox.awsguru.dev site into _site/: the landing page at / and the mdBook at /docs/.
# The mdBook version matches .github/workflows/docs.yml (MDBOOK_VERSION).
set -euo pipefail

MDBOOK_VERSION=0.5.4
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

if ! command -v mdbook >/dev/null || [ "$(mdbook --version)" != "mdbook v${MDBOOK_VERSION}" ]; then
  tmp="$(mktemp -d)"
  curl -sSfL "https://github.com/rust-lang/mdBook/releases/download/v${MDBOOK_VERSION}/mdbook-v${MDBOOK_VERSION}-x86_64-unknown-linux-musl.tar.gz" \
    | tar -xz -C "$tmp"
  export PATH="$tmp:$PATH"
fi

mdbook build docs/book
rm -rf _site
mkdir -p _site/docs
cp site/index.html site/style.css site/app.js _site/
cp -R docs/book/book/. _site/docs/
