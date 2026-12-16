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
cp site/index.html _site/
# Landing assets get a short content hash in their file name (style.<hash>.css), so a CDN
# can never pair new HTML with an old cached stylesheet or script. Only index.html keeps a fixed name.
for f in style.css app.js; do
  hash="$(sha256sum "site/$f" | cut -c1-8)"
  name="${f%.*}.${hash}.${f##*.}"
  cp "site/$f" "_site/$name"
  sed -i "s|\"$f\"|\"$name\"|" _site/index.html
  grep -q "\"$name\"" _site/index.html || { echo "build.sh: $f is not referenced in site/index.html" >&2; exit 1; }
done
cp -R docs/book/book/. _site/docs/
