#!/usr/bin/env bash
# Release build for LastCorp product gates.
set -euo pipefail
cd "$(dirname "$0")/.."
if [ -f rust-toolchain.toml ]; then
  rustup toolchain install --profile minimal
fi
cargo build --locked --release