#!/usr/bin/env bash
# Run inside the candidate's isolated dev app on each LastDB channel.
set -euo pipefail
cd "$(dirname "$0")/.."
: "${LASTDB_APP_DATA:?missing dev app data directory}"
bash scripts/run-manifest-steps.sh prepare probe

# Always check the locked source build, even when prepare installed an asset.
# When prepare built from source, reuse its Cargo directories in this job.
export CARGO_HOME="$LASTDB_APP_DATA/cargo-home"
export CARGO_TARGET_DIR="$LASTDB_APP_DATA/cargo-target"
cargo build --locked --release
