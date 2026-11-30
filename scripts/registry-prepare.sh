#!/usr/bin/env bash
# Prepare dist/lastcorp for a LastDB App Registry install.
#
# First choice on Darwin-arm64: download the release asset build-<commit> built
# by ci-required and verify its SHA256SUMS.
# Fallback on any platform: build a locked release binary from this checkout.
set -euo pipefail
cd "$(dirname "$0")/.."

repo="EdgeVector/lastcorp"
asset="lastcorp-darwin-arm64"
commit="$(git rev-parse HEAD)"
want_version="$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)"
mkdir -p dist

fetch_release() {
  local scratch="$1"
  gh release download "build-$commit" -R "$repo" -D "$scratch" -p "$asset" -p SHA256SUMS 2>/dev/null ||
    env -u GH_TOKEN -u GITHUB_TOKEN gh release download "build-$commit" -R "$repo" -D "$scratch" --clobber -p "$asset" -p SHA256SUMS 2>/dev/null ||
    curl -fsSL -o "$scratch/$asset" "https://github.com/$repo/releases/download/build-$commit/$asset" &&
    curl -fsSL -o "$scratch/SHA256SUMS" "https://github.com/$repo/releases/download/build-$commit/SHA256SUMS"
}

prepared=""
if [ "$(uname -s)-$(uname -m)" = "Darwin-arm64" ]; then
  scratch="$(mktemp -d "${TMPDIR:-/tmp}/lastcorp-prepare.XXXXXX")"
  if fetch_release "$scratch" 2>/dev/null && (cd "$scratch" && shasum -a 256 -c SHA256SUMS >/dev/null 2>&1); then
    install -m 755 "$scratch/$asset" dist/lastcorp
    prepared="the CI release asset build-$commit"
  fi
  rm -rf -- "$scratch"
fi

if [ -z "$prepared" ]; then
  echo "registry-prepare: building lastcorp from source for $commit"
  if [ -n "${LASTDB_APP_DATA:-}" ]; then
    mkdir -p "$LASTDB_APP_DATA/cargo-home" "$LASTDB_APP_DATA/cargo-target"
    export CARGO_HOME="$LASTDB_APP_DATA/cargo-home"
    export CARGO_TARGET_DIR="$LASTDB_APP_DATA/cargo-target"
  fi
  cargo build --locked --release
  install -m 755 "${CARGO_TARGET_DIR:-target}/release/lastcorp" dist/lastcorp
  prepared="a locked source build"
fi

got_version="$(./dist/lastcorp --version)"
if [ "$got_version" != "lastcorp $want_version" ]; then
  echo "registry-prepare: dist/lastcorp printed '$got_version', want 'lastcorp $want_version'" >&2
  exit 1
fi
echo "registry-prepare: dist/lastcorp is $prepared"
